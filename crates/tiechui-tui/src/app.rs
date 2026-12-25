//! TUI state driven by protocol events and keys; I/O lives in `lib.rs`.

mod follow_control;
mod key_dispatch;

pub(crate) use key_dispatch::{composer_delete_key, composer_selection_key, normalize_ctrl_key};

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui_core::style::{Modifier, Style};
use ratatui_core::text::{Line, Span};
use tiechui_protocol::{
    ApprovalId, Event, EventKind, InputContent, InputDelivery, Item, KnownItem, MessageId,
    ModelInfo, Op, QueuePauseReason, QueuedInput, SessionEpoch, Submission, SubmissionId,
    ThinkingLevel, ThreadId, TokenUsage, TurnId, TurnStatus,
};

use crate::activity::{self, elapsed};
use crate::command_usage::{self, CommandUsage};
use crate::commands::{self, Action, ArgumentCompletion, Builtin, Command};
use crate::composer::{self, Composer, Draft};
use crate::header::Header;
use crate::history::InputHistory;
use crate::mentions::{self, Index, Match};
use crate::pager::Pager;
use crate::paste;
use crate::paste_burst::PasteBurst;
use crate::prompt::Prompt;
use crate::resume::{self, Loaded, Resume};
use crate::select::{self, Select};
use crate::sheet;
use crate::status::{self, Git, GitFields, Phase, Snapshot, StatusLineConfig};
use crate::status_picker::StatusPicker;
use crate::theme::Theme;
use crate::transcript::Transcript;
use crate::wrap;
use crate::{Options, Target};

const STEER_INTERRUPT_GUARD_WINDOW: Duration = Duration::from_secs(3);
const STEER_INTERRUPT_NOTICE: &str = "Message received. Ignored one interrupt.";
const MARKER: &str = "› ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Running,
    Quit,
    Suspend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Armed {
    Clear,
    Quit,
}

/// What to do with inputs coming back from `Op::Retract`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backfill {
    Replace,
    Merge,
}

struct Mention {
    query: String,
    range: std::ops::Range<usize>,
    matches: Vec<Match>,
    selected: usize,
    skills: bool,
    navigated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexState {
    Idle,
    Requested,
    Loading,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ComposerLayout {
    top: usize,
    len: usize,
    indent: usize,
    content_width: usize,
    shell_stripped_first_row: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ComposerRect {
    rows: std::ops::Range<usize>,
    first_visible: usize,
    indent: usize,
    content_width: usize,
    shell_stripped_first_row: bool,
}

pub struct PasteTicket {
    draft: Draft,
    revision: u64,
    side_id: Option<String>,
    side: bool,
    thread: Option<(ThreadId, SessionEpoch)>,
    generation: u64,
}

pub struct App {
    paste_generation: u64,
    theme: Theme,
    theme_name: String,
    themes_dir: Option<PathBuf>,
    theme_picker: Option<crate::theme_picker::ThemePicker>,
    save_theme: Option<String>,
    save_model: Option<String>,
    save_thinking: Option<String>,
    save_permission_mode: Option<String>,
    width: usize,
    height: usize,
    thread: Option<(ThreadId, SessionEpoch)>,
    turn: Option<TurnId>,
    started: Option<Instant>,
    retry_waiting: bool,
    /// The reason, when it started and the latest progress step.
    compaction: Option<(tiechui_protocol::CompactionReason, Instant, String)>,
    retry_countdown: Option<(u32, Option<u32>, Instant)>,
    retry_available: bool,
    has_turns: bool,
    paused: Option<Instant>,
    /// Animation phase origin.
    epoch: Instant,
    transcript: Transcript,
    fullscreen: bool,
    main_view: Pager,
    main_body_height: usize,
    follow: follow_control::FollowControl,
    /// The last mouse position, for the control row under it.
    pointer: Option<(usize, usize)>,
    pager: Option<Pager>,
    selection: crate::selection::Selection,
    copy_on_select: bool,
    copy_hint: Option<(Span<'static>, Instant)>,
    context_panel: Option<crate::context::ContextPanel>,
    context_epoch: u64,
    side: Option<crate::btw::Panel>,
    side_epoch: u64,
    side_visible: bool,
    agents: Option<crate::subagents::Panel>,
    agents_visible: bool,
    agent_indicator: Option<String>,
    agent_pending: bool,
    shells: Option<crate::shells::Panel>,
    shells_visible: bool,
    shell_indicator: Option<String>,
    permission: crate::status::PermissionMode,
    /// Expanded transcript rows for the first `.0` cells at width `.1`.
    expanded: (usize, usize, Vec<Line<'static>>),
    outbox: Vec<(SubmissionId, Op)>,
    next_id: u64,
    startup: Vec<Op>,
    cwd: PathBuf,
    queue_hint: &'static str,
    composer: Composer,
    composer_rect: Option<ComposerRect>,
    composer_copy: Option<String>,
    focused: bool,
    refilled: bool,
    saved_refill: bool,
    steering: Vec<QueuedInput>,
    follow_up: Vec<QueuedInput>,
    queue_pause: Option<QueuePauseReason>,
    /// Drafts of inputs sent while a turn runs, restored exactly on retraction. The flag
    /// records whether the input has been seen in a queue, so consumed ones can be dropped.
    drafts: HashMap<SubmissionId, (Draft, bool)>,
    backfills: VecDeque<Backfill>,
    interrupting: bool,
    pending_steers: HashSet<SubmissionId>,
    steer_interrupt_guard: Option<Instant>,
    discard_typeahead: bool,
    armed: Option<Armed>,
    notice: Option<String>,
    stash: Option<Draft>,
    inputs: InputHistory,
    command_usage: CommandUsage,
    browsing: Option<(usize, u64)>,
    help: bool,
    jump: Option<bool>,
    paste_burst: PasteBurst,
    mention: Option<Mention>,
    dismissed: Option<(usize, String)>,
    index: Option<Index>,
    index_state: IndexState,
    resources: Vec<tiechui_protocol::Resource>,
    resource_picker: Option<(Draft, tiechui_protocol::ResourceKind)>,
    search_mode: mentions::Mode,
    index_root: Option<PathBuf>,
    index_generation: u64,
    index_cancel: tokio_util::sync::CancellationToken,
    session: Session,
    home: Option<PathBuf>,
    hostname: Option<String>,
    goal_status: Option<String>,
    loop_status: Option<String>,
    input_blocked: bool,
    status_line: StatusLineConfig,
    picker: Option<StatusPicker>,
    select: Option<Select>,
    /// The session's open request; activity is paused while it awaits an answer.
    prompt: Option<(ApprovalId, Option<TurnId>, Prompt)>,
    models: Vec<ModelInfo>,
    save: Option<StatusLineConfig>,
    git: Git,
    /// The fields `git` holds, or `None` once stale; one request runs at a time.
    git_fields: Option<GitFields>,
    git_loading: bool,
    commands: Vec<Command>,
    menu: Option<Menu>,
    /// The draft whose menu Esc closed; it stays closed until the draft changes.
    menu_dismissed: Option<String>,
    arg_menu: Option<ArgMenu>,
    arg_menu_dismissed: Option<String>,
    trust: Option<String>,
    quit: bool,
    resume: Option<Resume>,
    /// Counts resume pickers, so reads for a closed one are dropped.
    generation: u64,
    switch: Option<Target>,
    /// Set from leaving one session until the next one's thread starts.
    fresh: bool,
    /// What to say once the next session opens.
    arrival: Option<&'static str>,
    banner: bool,
    /// The next session to open prints the header.
    banner_due: bool,
}

struct Menu {
    matches: Vec<usize>,
    selected: usize,
}

struct ArgMenu {
    completion: ArgumentCompletion,
    selected: usize,
}

/// What the session reports about itself, for the status line.
#[derive(Default)]
struct Session {
    model: Option<ModelInfo>,
    thinking: Option<ThinkingLevel>,
    context: Option<TokenUsage>,
    total: TokenUsage,
    last: Option<TurnStatus>,
    /// A checkpoint replaced the context and no request has measured it since.
    compacted: bool,
}

/// Terminals where Alt+↑ is usually taken advertise Shift+← instead; both always work.
pub fn queue_hint(env: &dyn Fn(&str) -> Option<String>) -> &'static str {
    crate::capabilities::TerminalCapabilities::from_env_with(env).queue_hint()
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

fn parts(content: &[InputContent]) -> (String, Vec<(String, String)>) {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for part in content {
        match part {
            InputContent::Text { text } => texts.push(text.as_str()),
            InputContent::Image { mime_type, data } => {
                images.push((mime_type.clone(), data.clone()))
            }
            InputContent::ImageRef { .. } => {}
        }
    }
    (texts.join("\n"), images)
}

const SHORTCUTS: [(&str, &str); 15] = [
    (
        "enter",
        "send; while working, steer after the next tool call",
    ),
    ("tab", "queue a follow-up while working"),
    ("ctrl+enter", "send; while working, interrupt and send next"),
    ("shift+enter", "new line (also ctrl+j)"),
    ("esc", "back to bottom; interrupt; twice to clear the draft"),
    ("", "edit the last queued follow-up"),
    ("alt+s", "stash or restore the draft"),
    ("↑ / ↓", "browse input history"),
    (
        "pgup / pgdn",
        "scroll conversation (empty enter back to bottom)",
    ),
    (
        "alt+< / alt+>",
        "jump to top or bottom (also ctrl+home / ctrl+end)",
    ),
    ("@", "mention a file"),
    ("ctrl+-", "undo (ctrl+shift+z / alt+shift+z redo)"),
    ("ctrl+c", "clear; twice to quit"),
    ("ctrl+d", "quit when empty"),
    ("ctrl+z", "suspend"),
];

fn step_selection(key: &KeyEvent, selected: &mut usize, count: usize) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let count = count.max(1);
    if key.code == KeyCode::Up || (control && key.code == KeyCode::Char('p')) {
        *selected = (*selected + count - 1) % count;
        true
    } else if key.code == KeyCode::Down || (control && key.code == KeyCode::Char('n')) {
        *selected = (*selected + 1) % count;
        true
    } else {
        false
    }
}

fn is_ctrl_enter(key: &KeyEvent) -> bool {
    key.code == KeyCode::Enter
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
}

impl App {
    pub fn new(mut theme: Theme, width: usize, options: Options) -> Self {
        let theme_name = options
            .syntax_theme
            .clone()
            .unwrap_or_else(|| "automatic".into());
        if let Some(entry) = crate::theme_picker::catalog(options.themes_dir.as_deref())
            .into_iter()
            .find(|entry| entry.name == theme_name)
        {
            theme.syntax = entry.theme;
        }
        let command_usage = options
            .history
            .as_deref()
            .and_then(command_usage::path_from_history)
            .map(CommandUsage::load)
            .unwrap_or_default();
        let (inputs, warning) = options.history.map(InputHistory::load).unwrap_or_default();
        let transcript = Transcript::new(theme.clone(), width);
        Self {
            theme,
            theme_name,
            themes_dir: options.themes_dir,
            theme_picker: None,
            save_theme: None,
            save_model: None,
            save_thinking: None,
            save_permission_mode: None,
            width: width.max(1),
            height: 24,
            thread: None,
            turn: None,
            started: None,
            retry_waiting: false,
            compaction: None,
            retry_countdown: None,
            retry_available: false,
            has_turns: false,
            paused: None,
            epoch: Instant::now(),
            transcript,
            fullscreen: !options.no_alt_screen,
            main_view: Pager::default(),
            main_body_height: 0,
            follow: follow_control::FollowControl::default(),
            pointer: None,
            pager: None,
            selection: crate::selection::Selection::default(),
            copy_on_select: options.copy_on_select,
            copy_hint: None,
            context_panel: None,
            context_epoch: 0,
            side: None,
            side_epoch: 0,
            side_visible: false,
            agents: None,
            agents_visible: false,
            agent_indicator: None,
            agent_pending: false,
            shells: None,
            shells_visible: false,
            shell_indicator: None,
            permission: Default::default(),
            expanded: (0, 0, Vec::new()),
            outbox: Vec::new(),
            next_id: 0,
            startup: options.startup,
            cwd: options.cwd.clone(),
            queue_hint: options.queue_hint.unwrap_or("alt+up"),
            composer: Composer::default(),
            composer_rect: None,
            composer_copy: None,
            focused: true,
            refilled: false,
            saved_refill: false,
            steering: Vec::new(),
            follow_up: Vec::new(),
            queue_pause: None,
            drafts: HashMap::new(),
            backfills: VecDeque::new(),
            interrupting: false,
            pending_steers: HashSet::new(),
            steer_interrupt_guard: None,
            discard_typeahead: false,
            armed: None,
            notice: warning,
            stash: None,
            inputs,
            command_usage,
            browsing: None,
            help: false,
            jump: None,
            paste_burst: PasteBurst::default(),
            mention: None,
            dismissed: None,
            index: None,
            paste_generation: 0,
            index_state: IndexState::Idle,
            resources: vec![],
            resource_picker: None,
            search_mode: mentions::Mode::default(),
            index_root: None,
            index_generation: 0,
            index_cancel: tokio_util::sync::CancellationToken::new(),
            session: Session::default(),
            home: options.home.clone(),
            hostname: options.hostname,
            goal_status: None,
            loop_status: None,
            input_blocked: false,
            status_line: options.status_line,
            picker: None,
            select: None,
            prompt: None,
            models: Vec::new(),
            save: None,
            git: Git::default(),
            git_fields: None,
            git_loading: false,
            commands: commands::catalog(&[]),
            menu: None,
            menu_dismissed: None,
            arg_menu: None,
            arg_menu_dismissed: None,
            trust: None,
            quit: false,
            resume: options
                .pick
                .then(|| Resume::new(1, true, options.cwd.clone(), options.home.clone(), now_ms())),
            generation: 1,
            switch: None,
            fresh: false,
            arrival: None,
            banner: options.banner,
            banner_due: options.banner,
        }
    }

    fn print_header(&mut self) {
        if !self.transcript.header_pending() {
            return;
        }
        let model = self.session.model.as_ref();
        self.transcript.header(Header {
            model: model.map(|model| model.id.clone()),
            thinking: model
                .filter(|model| model.reasoning)
                .and(self.session.thinking)
                .map(|level| status::thinking_name(level).to_owned()),
            cwd: status::compact_path(&self.cwd, self.home.as_deref()),
        });
    }

    pub fn thread(&self) -> Option<&(ThreadId, SessionEpoch)> {
        self.thread.as_ref()
    }

    pub fn running(&self) -> bool {
        self.turn.is_some()
    }

    fn tracks_input_block(&self) -> bool {
        self.goal_status.is_some()
            || self.loop_status.is_some()
            || self.agent_pending
            || self.shells.as_ref().is_some_and(|panel| !panel.is_empty())
    }

    pub fn take_submissions(&mut self) -> Vec<Submission> {
        let Some((thread_id, epoch)) = self.thread.clone().filter(|_| !self.fresh) else {
            return Vec::new();
        };
        let blocked = self.blocks_background_turns();
        // Drafts hold back module work that starts turns on its own.
        if self.tracks_input_block() && blocked != self.input_blocked {
            self.input_blocked = blocked;
            self.send(Op::InputState { blocked });
        }
        std::mem::take(&mut self.outbox)
            .into_iter()
            .map(|(id, op)| Submission {
                id,
                thread_id: thread_id.clone(),
                epoch,
                op,
            })
            .collect()
    }

    pub fn take_history(&mut self) -> Vec<Line<'static>> {
        self.transcript.take_history()
    }

    pub fn take_theme_save(&mut self) -> Option<String> {
        self.save_theme.take()
    }

    /// A model picked with `/model`, as `<provider>/<model>`.
    pub fn take_model_save(&mut self) -> Option<String> {
        self.save_model.take()
    }

    /// A thinking level picked with `/thinking` or the model picker, as the config spells it.
    pub fn take_thinking_save(&mut self) -> Option<String> {
        self.save_thinking.take()
    }

    /// A mode chosen with `/permissions`: `rules`, `auto` or `yolo`.
    pub fn take_permission_mode_save(&mut self) -> Option<String> {
        self.save_permission_mode.take()
    }

    pub fn reload_theme(&mut self, name: Option<String>) {
        self.theme_name = name.unwrap_or_else(|| "automatic".into());
        let entries = crate::theme_picker::catalog(self.themes_dir.as_deref());
        self.theme.syntax = entries
            .into_iter()
            .find(|entry| entry.name == self.theme_name)
            .and_then(|entry| entry.theme);
        self.theme_changed();
    }

    fn theme_changed(&mut self) {
        self.transcript.set_theme(self.theme.clone());
        self.expanded = (0, 0, Vec::new());
    }

    pub fn colors(
        &mut self,
        foreground: Option<crate::palette::Rgb>,
        background: Option<crate::palette::Rgb>,
    ) {
        let palette = crate::palette::Palette {
            foreground: foreground.or(self.theme.palette.foreground),
            background: background.or(self.theme.palette.background),
            ..self.theme.palette
        };
        if palette != self.theme.palette {
            let syntax = self.theme.syntax.clone();
            self.theme = Theme::new(palette);
            self.theme.syntax = syntax;
            self.theme_changed();
            self.transcript.schedule_reflow(Instant::now());
        }
    }

    /// The working directory to index once, the first time `@` is typed.
    pub fn take_index_request(
        &mut self,
    ) -> Option<(PathBuf, u64, tokio_util::sync::CancellationToken)> {
        (self.index_state == IndexState::Requested).then(|| {
            self.index_state = IndexState::Loading;
            (
                self.index_root.clone().unwrap_or_else(|| self.cwd.clone()),
                self.index_generation,
                self.index_cancel.clone(),
            )
        })
    }

    /// The git facts the visible items need, when they are missing or stale.
    pub fn take_git_request(&mut self) -> Option<(PathBuf, GitFields)> {
        let mut items = self.status_line.items.clone();
        if let Some(picker) = &self.picker {
            items.extend(picker.selection().items);
        }
        let fields = GitFields::of(&items);
        if self.git_loading || self.git_fields == Some(fields) {
            return None;
        }
        if !fields.any() {
            self.git_fields = Some(fields);
            return None;
        }
        self.git_loading = true;
        Some((self.cwd.clone(), fields))
    }

    pub fn set_git(&mut self, fields: GitFields, git: Git) {
        self.git_loading = false;
        self.git = git;
        self.git_fields = Some(fields);
    }

    /// A `/statusline` choice to persist.
    pub fn take_save(&mut self) -> Option<StatusLineConfig> {
        self.save.take()
    }

    pub fn set_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }

    /// `/trust` arguments to apply to the project's trust decision.
    pub fn take_trust(&mut self) -> Option<String> {
        self.trust.take()
    }

    /// Where the current session works.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The session `/new`, `/resume` or `/reload` asked for, and the epoch it starts at. The
    /// current one is left at once: the host ends it before opening the next.
    pub fn take_switch(&mut self) -> Option<(Target, SessionEpoch)> {
        let target = self.switch.take()?;
        self.release_index();
        self.mention = None;
        self.resources.clear();
        self.close_resource_picker();
        self.paste_generation += 1;
        let epoch = SessionEpoch(self.thread.as_ref().map_or(0, |(_, epoch)| epoch.0 + 1));
        self.arrival = Some(match target {
            Target::New => "New session started",
            Target::Resume(_) => "Resumed session",
            Target::Reload => "Reloaded",
        });
        self.selection.clear();
        self.copy_hint = None;
        self.follow.hide();
        if target != Target::Reload {
            self.transcript.reset();
            self.main_view = Pager::default();
            self.follow.reset();
            self.expanded = (0, 0, Vec::new());
            self.banner_due = self.banner;
            self.has_turns = false;
        }
        self.goal_status = None;
        self.loop_status = None;
        self.input_blocked = false;
        self.turn = None;
        self.started = None;
        self.paused = None;
        self.retry_waiting = false;
        self.retry_countdown = None;
        self.retry_available = false;
        self.outbox.clear();
        self.steering.clear();
        self.follow_up.clear();
        self.queue_pause = None;
        self.drafts.clear();
        self.backfills.clear();
        self.interrupting = false;
        self.clear_steer_guard();
        self.paste_burst.clear_after_explicit_paste();
        self.prompt = None;
        self.select = None;
        self.pager = None;
        self.agents = None;
        self.agents_visible = false;
        self.agent_indicator = None;
        self.agent_pending = false;
        self.shells = None;
        self.shells_visible = false;
        self.shell_indicator = None;
        self.context_panel = None;
        self.side = None;
        self.side_visible = false;
        self.menu = None;
        self.arg_menu = None;
        self.arg_menu_dismissed = None;
        self.session = Session::default();
        self.models.clear();
        self.commands = commands::catalog(&[]);
        self.fresh = target != Target::Reload;
        Some((target, epoch))
    }

    /// The host opened the next session; `warnings` are what preparing it reported.
    pub fn opened(
        &mut self,
        cwd: PathBuf,
        status_line: StatusLineConfig,
        copy_on_select: bool,
        warnings: Vec<String>,
    ) {
        self.selection.clear();
        self.copy_hint = None;
        self.follow.reset();
        self.copy_on_select = copy_on_select;
        self.status_line = status_line;
        self.cwd = cwd;
        self.paste_generation += 1;
        self.release_index();
        self.mention = None;
        self.resources.clear();
        self.close_resource_picker();
        self.git_fields = None;
        if !warnings.is_empty() {
            self.transcript.info("session".into(), warnings.join("\n"));
        }
        self.notice = self.arrival.take().map(str::to_owned);
    }

    /// Reads the resume picker is waiting for.
    pub fn take_reads(&mut self) -> Option<resume::Reads> {
        let resume = self.resume.as_mut()?;
        let reads = resume.take_reads();
        (!reads.is_empty()).then(|| resume::Reads {
            generation: resume.generation,
            cancel: resume.cancel(),
            reads,
        })
    }

    /// A read's result, dropped unless the picker that asked is still open.
    pub fn loaded(&mut self, generation: u64, loaded: Loaded) {
        if let Some(resume) = &mut self.resume
            && resume.generation == generation
        {
            resume.loaded(loaded);
        }
    }

    /// A report from work done outside the session, such as `/trust`.
    pub fn command_output(&mut self, name: &str, text: String) {
        let before = self.transcript.content_revision();
        let title = if name == tiechui_protocol::BTW_SHARE {
            "Shared side answer".into()
        } else {
            format!("/{name}")
        };
        self.transcript.info(title, text);
        self.note_transcript_activity(before);
    }

    fn release_index(&mut self) {
        self.index_cancel.cancel();
        self.index_cancel = tokio_util::sync::CancellationToken::new();
        self.index_generation += 1;
        self.index = None;
        self.index_root = None;
        self.index_state = IndexState::Idle;
    }

    pub fn set_index_result(&mut self, generation: u64, index: Index) {
        if generation == self.index_generation && !self.index_cancel.is_cancelled() {
            self.set_index(index);
        }
    }

    pub fn set_index(&mut self, index: Index) {
        self.index = Some(index);
        self.refresh_mention();
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.selection.clear();
        self.composer.clear_selection();
        self.composer_rect = None;
        if let Some(side) = &mut self.side {
            side.composer.clear_selection();
        }
        self.follow.hide();
        if self.width != width.max(1) || self.height != height.max(1) {
            self.transcript.schedule_reflow(Instant::now());
        }
        self.width = width.max(1);
        self.height = height.max(1);
        self.transcript.resize(self.width);
    }

    pub fn reflow_pending(&self) -> bool {
        self.transcript.reflow_pending()
    }

    pub fn reflow(&mut self, now: Instant, cap: usize) -> Option<Vec<Line<'static>>> {
        self.transcript.reflow(now, cap)
    }

    fn send(&mut self, op: Op) -> SubmissionId {
        self.next_id += 1;
        let id = SubmissionId(format!("tui-{}", self.next_id));
        self.outbox.push((id.clone(), op));
        id
    }

    pub fn event(&mut self, event: Event) {
        self.event_at(event, Instant::now());
    }

    pub fn event_at(&mut self, event: Event, now: Instant) {
        let before = self.transcript.content_revision();
        let started = matches!(event.event, EventKind::ThreadStarted { .. });
        self.apply_event(event, now);
        if started && self.main_view.following() {
            self.follow.reset();
        } else {
            self.note_transcript_activity(before);
        }
        self.sync_follow_state();
    }

    fn is_stale_event(&self, event: &Event) -> bool {
        let Some((thread, epoch)) = &self.thread else {
            return false;
        };
        match event.epoch.0.cmp(&epoch.0) {
            Ordering::Less => true,
            Ordering::Equal => event.thread_id != *thread,
            // A later epoch opens with its thread, which may be another session's.
            Ordering::Greater => !matches!(event.event, EventKind::ThreadStarted { .. }),
        }
    }

    fn should_flush_pending_header(&self, kind: &EventKind) -> bool {
        self.transcript.header_pending()
            && !matches!(
                kind,
                EventKind::SessionUpdated { .. }
                    | EventKind::ComposerRestored { .. }
                    | EventKind::TokenUsageUpdated { .. }
            )
    }

    fn apply_event(&mut self, event: Event, now: Instant) {
        if self.is_stale_event(&event) {
            return;
        }
        // The session reports its model right after the thread starts; anything else first
        // releases the header with what is known.
        if self.should_flush_pending_header(&event.event) {
            self.print_header();
        }
        let submission_id = event.submission_id;
        match event.event {
            EventKind::ThreadStarted { .. }
            | EventKind::TurnStarted { .. }
            | EventKind::ItemStarted { .. }
            | EventKind::ItemDelta { .. }
            | EventKind::ItemCompleted { .. }
            | EventKind::TurnCompleted { .. } => {
                self.apply_turn_event(submission_id.as_ref(), event.event, now);
            }
            EventKind::CompactionStarted { .. }
            | EventKind::CompactionProgress { .. }
            | EventKind::CompactionEnded { .. }
            | EventKind::RetryAvailable { .. }
            | EventKind::RequestRetry { .. } => self.apply_recovery_event(event.event, now),
            EventKind::SessionUpdated { .. }
            | EventKind::TokenUsageUpdated { .. }
            | EventKind::ModelsUpdated { .. }
            | EventKind::ResourcesUpdated { .. }
            | EventKind::CommandsUpdated { .. } => self.apply_session_event(event.event),
            EventKind::ApprovalRequested { .. }
            | EventKind::ApprovalResolved { .. }
            | EventKind::QueueUpdated { .. }
            | EventKind::InputRetracted { .. } => self.apply_interaction_event(event.event, now),
            EventKind::ComposerRestored { .. }
            | EventKind::ComposerRefilled { .. }
            | EventKind::DraftImagesDetached
            | EventKind::CommandOutput { .. }
            | EventKind::CommandPanel { .. }
            | EventKind::Error { .. } => self.apply_ui_event(event.event),
            EventKind::Extension { name, data } => self.on_extension_event(name, data, now),
        }
    }

    fn apply_turn_event(
        &mut self,
        submission_id: Option<&SubmissionId>,
        event: EventKind,
        now: Instant,
    ) {
        match event {
            EventKind::ThreadStarted { thread, replay } => {
                self.on_thread_started(thread, replay, now);
            }
            EventKind::TurnStarted { turn } => self.on_turn_started(turn.id, now),
            EventKind::ItemStarted {
                item: Item::Known(item),
                ..
            } => {
                self.has_turns = true;
                self.note_steer_item_receipt(submission_id, &item, now);
                self.transcript.started(item, now);
            }
            EventKind::ItemDelta { item_id, delta, .. } => self.transcript.delta(&item_id, &delta),
            EventKind::ItemCompleted { item, .. } => {
                self.on_item_completed(submission_id, item, now);
            }
            EventKind::TurnCompleted { turn } => self.on_turn_completed(turn.status, now),
            _ => {}
        }
    }

    fn on_turn_started(&mut self, turn_id: TurnId, now: Instant) {
        self.has_turns = true;
        self.composer.reset_escape();
        self.clear_steer_guard();
        self.compaction = None;
        self.retry_waiting = false;
        self.retry_countdown = None;
        self.notice = None;
        self.turn = Some(turn_id);
        self.started = Some(now);
        self.paused = None;
        self.refresh_menu();
    }

    fn on_turn_completed(&mut self, status: TurnStatus, now: Instant) {
        self.has_turns = true;
        self.release_index();
        self.retry_waiting = false;
        self.retry_countdown = None;
        if self.retry_available {
            self.notice = Some("/retry retry the failed request".into());
        }
        self.close_prompt(now);
        let worked = self.started.take().map(|started| now - started);
        self.turn = None;
        self.interrupting = false;
        self.clear_steer_guard();
        self.session.last = Some(status);
        // Tools may have committed or switched branches.
        if self.git_fields.is_some_and(GitFields::any) {
            self.git_fields = None;
        }
        self.transcript.turn_completed(status, worked);
        self.refresh_menu();
        self.refresh_mention();
    }

    fn compaction_step(
        phase: tiechui_protocol::CompactionPhase,
        retries: u32,
        shrinks: u32,
    ) -> String {
        let mut step = vec![
            match phase {
                tiechui_protocol::CompactionPhase::Prepare => "preparing",
                tiechui_protocol::CompactionPhase::Summarize => "summarizing",
                tiechui_protocol::CompactionPhase::Restore => "restoring context",
                tiechui_protocol::CompactionPhase::Commit => "saving",
            }
            .to_owned(),
        ];
        if retries > 0 {
            step.push(format!("retry {retries}"));
        }
        if shrinks > 0 {
            step.push(format!("trimmed {shrinks}×"));
        }
        step.join(" · ")
    }

    fn on_compaction_ended(
        &mut self,
        reason: tiechui_protocol::CompactionReason,
        aborted: bool,
        error: Option<String>,
        paused: Option<String>,
        now: Instant,
    ) {
        self.compaction = None;
        self.retry_waiting = false;
        self.retry_countdown = None;
        self.resume_activity(now);
        if aborted {
            self.transcript.error(
                if reason == tiechui_protocol::CompactionReason::Manual {
                    "Compaction cancelled"
                } else {
                    "Auto-compaction cancelled"
                }
                .into(),
            );
        } else if let Some(error) = error {
            self.transcript.error(error);
        }
        if let Some(paused) = paused {
            self.transcript.warning(paused);
        }
    }

    fn on_request_retry(
        &mut self,
        attempt: u32,
        max_retries: Option<u32>,
        delay_ms: Option<u64>,
        now: Instant,
    ) {
        self.retry_waiting = delay_ms.is_some();
        self.retry_countdown =
            delay_ms.map(|delay| (attempt, max_retries, now + Duration::from_millis(delay)));
        if self.retry_waiting {
            self.paused.get_or_insert(now);
        } else {
            self.resume_activity(now);
        }
        self.refresh_menu();
    }

    fn apply_recovery_event(&mut self, event: EventKind, now: Instant) {
        match event {
            EventKind::CompactionStarted { reason } => {
                self.compaction = Some((reason, now, String::new()));
                self.retry_waiting = false;
                self.retry_countdown = None;
                self.resume_activity(now);
            }
            EventKind::CompactionProgress {
                reason,
                phase,
                retries,
                shrinks,
            } => {
                let started = self.compaction.as_ref().map_or(now, |(_, at, _)| *at);
                self.compaction = Some((
                    reason,
                    started,
                    Self::compaction_step(phase, retries, shrinks),
                ));
            }
            EventKind::CompactionEnded {
                reason,
                aborted,
                error,
                paused,
                ..
            } => self.on_compaction_ended(reason, aborted, error, paused, now),
            EventKind::RetryAvailable { available } => {
                self.retry_available = available;
                if available && !self.running() {
                    self.notice = Some("/retry retry the failed request".into());
                }
                self.refresh_menu();
            }
            EventKind::RequestRetry {
                attempt,
                max_retries,
                delay_ms,
                ..
            } => self.on_request_retry(attempt, max_retries, delay_ms, now),
            _ => {}
        }
    }

    fn on_commands_updated(&mut self, commands: Vec<tiechui_protocol::CommandInfo>) {
        let chosen = self
            .menu
            .as_ref()
            .and_then(|menu| menu.matches.get(menu.selected))
            .map(|index| self.commands[*index].info.name.clone());
        self.commands = commands::catalog(&commands);
        self.refresh_menu();
        self.refresh_arg_menu();
        if let (Some(name), Some(menu)) = (chosen, &mut self.menu)
            && let Some(at) = menu
                .matches
                .iter()
                .position(|index| self.commands[*index].info.name == name)
        {
            menu.selected = at;
        }
    }

    fn apply_session_event(&mut self, event: EventKind) {
        match event {
            EventKind::SessionUpdated {
                model,
                thinking,
                context,
                total,
                ..
            } => {
                self.composer.reset_escape();
                self.session.model = Some(model);
                self.session.thinking = thinking;
                self.session.compacted &= context.is_none();
                self.session.context = context;
                self.session.total = total;
                self.refresh_menu();
                self.refresh_arg_menu();
                self.print_header();
            }
            EventKind::TokenUsageUpdated { last, total, .. } => {
                self.session.compacted = false;
                self.session.context = Some(last);
                self.session.total = total;
            }
            EventKind::ModelsUpdated { models } => {
                self.models = models;
                self.refresh_arg_menu();
            }
            EventKind::ResourcesUpdated { resources } => {
                self.resources = resources;
                self.refresh_mention();
            }
            EventKind::CommandsUpdated { commands } => self.on_commands_updated(commands),
            _ => {}
        }
    }

    fn on_approval_requested(
        &mut self,
        turn_id: Option<TurnId>,
        approval_id: ApprovalId,
        request: tiechui_protocol::ApprovalRequest,
        now: Instant,
    ) {
        self.composer.reset_escape();
        if let tiechui_protocol::ApprovalRequest::Rewind { panel } = &request
            && let Some((id, _, Prompt::Rewind(prompt))) = &mut self.prompt
            && *id == approval_id
        {
            prompt.update(panel.clone());
            return;
        }
        self.close_prompt(now);
        let prompt = Prompt::new(request, &self.cwd, self.home.as_deref());
        self.prompt = Some((approval_id, turn_id, prompt));
        self.paused.get_or_insert(now);
    }

    fn apply_interaction_event(&mut self, event: EventKind, now: Instant) {
        match event {
            EventKind::ApprovalRequested {
                turn_id,
                approval_id,
                request,
            } => self.on_approval_requested(turn_id, approval_id, request, now),
            EventKind::ApprovalResolved { approval_id }
                if self
                    .prompt
                    .as_ref()
                    .is_some_and(|(id, ..)| *id == approval_id) =>
            {
                self.close_prompt(now);
            }
            EventKind::QueueUpdated {
                steering,
                follow_up,
                paused,
                pause_reason,
            } => self.on_queue_updated(
                steering,
                follow_up,
                paused.then(|| pause_reason.unwrap_or(QueuePauseReason::User)),
                now,
            ),
            EventKind::InputRetracted { inputs } => self.backfill(&inputs),
            _ => {}
        }
    }

    fn apply_ui_event(&mut self, event: EventKind) {
        match event {
            EventKind::ComposerRestored { content } if self.composer.is_empty() => {
                self.refill(content);
            }
            EventKind::ComposerRefilled { content } => {
                self.clear_typeahead();
                self.refill(content);
            }
            EventKind::DraftImagesDetached => {
                self.composer.detach_images();
                self.saved_refill = false;
            }
            EventKind::CommandOutput { name, text } if !text.is_empty() => {
                self.command_output(&name, text);
            }
            EventKind::CommandPanel { panel, view, .. } => {
                self.composer.reset_escape();
                self.context_epoch += 1;
                self.context_panel = Some(crate::context::ContextPanel::new(*panel, view));
            }
            EventKind::Error { message } => self.transcript.error(message),
            _ => {}
        }
    }

    fn on_status_extension(&mut self, name: &str, data: &serde_json::Value) -> bool {
        match name {
            "tiechui.goal.status" => self.goal_status = data.as_str().map(str::to_owned),
            "tiechui.loop.status" => self.loop_status = data.as_str().map(str::to_owned),
            "module.notice" => self.notice = data.as_str().map(str::to_owned),
            "rewind.closed" | "fork.closed" | "fork.completed" => {
                self.on_transition_extension(name, data);
            }
            _ => return false,
        }
        true
    }

    fn on_extension_event(&mut self, name: String, data: serde_json::Value, now: Instant) {
        if self.on_status_extension(&name, &data) {
            return;
        }
        match name.as_str() {
            tiechui_protocol::RESOURCE_PICKER_EVENT => self.on_resource_picker_event(data),
            tiechui_protocol::SUBAGENTS_EVENT => self.on_subagents_event(data, now),
            tiechui_protocol::SHELLS_EVENT => self.on_shells_event(data),
            tiechui_protocol::PERMISSION_MODE_EVENT => {
                if let Ok(mode) = serde_json::from_value(data) {
                    self.permission = mode;
                }
            }
            tiechui_protocol::BTW_EVENT => self.on_btw_event(data),
            _ => {}
        }
    }

    fn on_resource_picker_event(&mut self, data: serde_json::Value) {
        let Ok(request) = serde_json::from_value::<tiechui_protocol::ResourcePickerRequest>(data)
        else {
            return;
        };
        if self.resource_picker.is_none() {
            self.resource_picker = Some((self.composer.draft(), request.kind));
        }
        self.composer
            .set_text(if request.kind == tiechui_protocol::ResourceKind::Skill {
                "$"
            } else {
                "@"
            });
        self.menu = None;
        self.dismissed = None;
        self.refresh_mention();
    }

    fn on_shells_event(&mut self, data: serde_json::Value) {
        let Ok(view) = serde_json::from_value::<tiechui_protocol::ShellsView>(data) else {
            return;
        };
        self.shell_indicator = crate::shells::indicator(&view);
        let open = view.open;
        match &mut self.shells {
            Some(panel) => panel.update(view),
            None => self.shells = Some(crate::shells::Panel::new(view)),
        }
        if open && self.can_open_fullscreen_panel() {
            self.shells_visible = true;
        }
        if self.shells_visible
            && let Some(data) = self.shells.as_mut().and_then(|panel| panel.follow())
        {
            self.send(Op::CommandInput {
                name: "shells".into(),
                data,
            });
        }
    }

    fn on_btw_update(&mut self, view: tiechui_protocol::BtwView, open: bool) {
        if let Some(side) = &mut self.side {
            if side.view.id == view.id {
                side.update(view);
            } else if open {
                self.side_epoch += 1;
                self.side = Some(crate::btw::Panel::new(view));
            }
        } else {
            self.side_epoch += 1;
            self.side = Some(crate::btw::Panel::new(view));
        }
        if open && self.can_open_fullscreen_panel() {
            self.side_visible = true;
        }
    }

    fn on_btw_models(&mut self, models: &[ModelInfo], current: Option<&ModelInfo>) {
        let mut choices = select::models(models, current, None);
        for choice in &mut choices {
            choice.op = Op::RunCommand {
                name: "btw".into(),
                arguments: format!("model {}", choice.name),
            };
            choice.thinking = None;
        }
        let meta = format!("{} models", choices.len());
        if let Err(select) = Select::open("Side conversation model", meta, choices, "") {
            self.select = Some(select);
        }
    }

    fn on_btw_event(&mut self, data: serde_json::Value) {
        let Ok(event) = serde_json::from_value::<tiechui_protocol::BtwEvent>(data) else {
            return;
        };
        match event {
            tiechui_protocol::BtwEvent::Closed => {
                self.side = None;
                self.side_visible = false;
            }
            tiechui_protocol::BtwEvent::Update { view, open } => self.on_btw_update(view, open),
            tiechui_protocol::BtwEvent::Models { models, current } => {
                self.on_btw_models(&models, current.as_ref());
            }
        }
    }

    fn on_thread_started(&mut self, thread: tiechui_protocol::Thread, replay: bool, now: Instant) {
        let switched_branch =
            replay || self.thread.as_ref().is_some_and(|(id, _)| *id != thread.id);
        if switched_branch {
            self.clear_typeahead();
        }
        self.clear_steer_guard();
        self.reset_thread_panels();
        self.composer.reset_escape();
        let first = std::mem::take(&mut self.fresh) | self.thread.is_none();
        self.thread = Some((thread.id, thread.epoch));
        self.has_turns = !thread.turns.is_empty();
        if first && std::mem::take(&mut self.banner_due) {
            self.transcript.hold_header();
        }
        if first || replay {
            self.transcript.replay(&thread.turns, now);
        }
        self.session.compacted = Self::last_item_is_compaction(&thread.turns);
        if first {
            for op in std::mem::take(&mut self.startup) {
                self.send(op);
            }
        }
    }

    fn reset_thread_panels(&mut self) {
        self.side = None;
        self.side_visible = false;
        self.agents = None;
        self.agents_visible = false;
        self.agent_indicator = None;
        self.agent_pending = false;
        self.shells = None;
        self.shells_visible = false;
        self.shell_indicator = None;
    }

    fn last_item_is_compaction(turns: &[tiechui_protocol::Turn]) -> bool {
        turns
            .iter()
            .flat_map(|turn| &turn.items)
            .rev()
            .find_map(|item| match item {
                Item::Known(item) => Some(item),
                _ => None,
            })
            .is_some_and(|item| matches!(item, KnownItem::Compaction { .. }))
    }

    fn on_item_completed(
        &mut self,
        submission_id: Option<&SubmissionId>,
        item: Item,
        now: Instant,
    ) {
        self.has_turns = true;
        match item {
            Item::Known(item) => {
                self.note_steer_item_receipt(submission_id, &item, now);
                if matches!(item, KnownItem::Compaction { .. }) {
                    self.session.compacted = true;
                }
                self.transcript.completed(item, now);
            }
            Item::Custom { .. } => self.transcript.custom_completed(&item),
        }
    }

    fn on_queue_updated(
        &mut self,
        steering: Vec<QueuedInput>,
        follow_up: Vec<QueuedInput>,
        pause: Option<QueuePauseReason>,
        now: Instant,
    ) {
        let live: HashSet<&SubmissionId> = steering
            .iter()
            .chain(&follow_up)
            .map(|input| &input.submission_id)
            .collect();
        self.drafts.retain(|id, (_, seen)| {
            if live.contains(id) {
                *seen = true;
            }
            live.contains(id) || !*seen
        });
        self.track_steer_queue_transition(&steering, &follow_up, now);
        self.steering = steering;
        self.follow_up = follow_up;
        if self.queue_pause != pause {
            self.queue_pause = pause;
            self.refresh_menu();
        }
    }

    fn track_steer_queue_transition(
        &mut self,
        next_steering: &[QueuedInput],
        next_follow_up: &[QueuedInput],
        now: Instant,
    ) {
        if !self.running() {
            return;
        }
        for input in next_steering {
            self.pending_steers.insert(input.submission_id.clone());
        }
        for input in next_follow_up {
            self.pending_steers.remove(&input.submission_id);
        }
        if !next_steering.is_empty() {
            self.steer_interrupt_guard = None;
            return;
        }
        let mut acknowledged = false;
        for previous in &self.steering {
            acknowledged |= self.pending_steers.remove(&previous.submission_id);
        }
        if acknowledged && !self.interrupting {
            self.steer_interrupt_guard = Some(now + STEER_INTERRUPT_GUARD_WINDOW);
        }
    }

    fn note_steer_item_receipt(
        &mut self,
        submission_id: Option<&SubmissionId>,
        item: &KnownItem,
        now: Instant,
    ) {
        if !self.running()
            || self.interrupting
            || !self.steering.is_empty()
            || !matches!(item, KnownItem::UserMessage { .. })
        {
            return;
        }
        if let Some(id) = submission_id
            && self.pending_steers.remove(id)
        {
            self.steer_interrupt_guard = Some(now + STEER_INTERRUPT_GUARD_WINDOW);
        }
    }

    fn clear_steer_guard(&mut self) {
        self.pending_steers.clear();
        self.steer_interrupt_guard = None;
    }

    pub(super) fn steer_interrupt_guard_active(&self, now: Instant) -> bool {
        self.steer_interrupt_guard.is_some_and(|until| now <= until)
    }

    pub(super) fn try_ignore_steer_interrupt(&mut self, now: Instant) -> bool {
        if !self.steer_interrupt_guard_active(now) {
            self.steer_interrupt_guard = None;
            return false;
        }
        self.steer_interrupt_guard = None;
        self.notice = Some(STEER_INTERRUPT_NOTICE.into());
        true
    }

    fn on_transition_extension(&mut self, name: &str, data: &serde_json::Value) {
        let committed = name != "rewind.closed"
            || data.get("committed").and_then(serde_json::Value::as_bool) == Some(true);
        if committed {
            self.clear_typeahead();
        }
    }

    pub(super) fn clear_typeahead(&mut self) {
        self.paste_burst.clear_after_explicit_paste();
        self.jump = None;
        self.armed = None;
        self.composer.reset_escape();
        self.discard_typeahead = true;
    }

    pub fn take_discard_typeahead(&mut self) -> bool {
        std::mem::take(&mut self.discard_typeahead)
    }

    pub fn discard_typeahead_pending(&self) -> bool {
        self.discard_typeahead
    }

    pub fn has_pending_paste_burst(&self) -> bool {
        self.paste_burst.is_active()
    }

    pub fn flush_paste_burst(&mut self, now: Instant) -> bool {
        let Some(text) = self.paste_burst.flush_if_due(now) else {
            return false;
        };
        self.apply_unbracketed_paste(&text);
        true
    }

    pub(super) fn flush_paste_burst_immediately(&mut self) {
        if let Some(text) = self.paste_burst.flush_before_modified_input() {
            self.apply_unbracketed_paste(&text);
        }
    }

    pub(super) fn apply_unbracketed_paste(&mut self, text: &str) {
        let normalized = paste::normalize(text);
        if composer::should_collapse(&normalized) {
            self.composer.insert_paste(&normalized);
        } else if !normalized.is_empty() {
            self.composer.insert(&normalized);
        }
        self.refresh_popups();
        self.sync_follow_state();
    }

    fn on_subagents_event(&mut self, data: serde_json::Value, now: Instant) {
        let Ok(view) = serde_json::from_value::<tiechui_protocol::SubagentsView>(data) else {
            return;
        };
        self.agent_indicator = crate::subagents::indicator(&view);
        self.agent_pending = view.has_pending_work();
        if self.transcript.update_subagents(&view.records) {
            self.expanded = (0, 0, Vec::new());
            self.transcript.schedule_reflow(now);
        }
        if let Some(panel) = &mut self.agents {
            panel.update(view.records);
        } else {
            self.agents = Some(crate::subagents::Panel::new(view.records));
        }
        if view.open && self.can_open_fullscreen_panel() {
            self.agents_visible = true;
        }
    }

    fn background_foreground_work(&mut self) -> bool {
        if !self.running() || !self.composer.is_empty() || self.composer.image_count() > 0 {
            return false;
        }
        let (bash, subagent) = self.transcript.foreground_blocking();
        if bash {
            self.send(Op::CommandInput {
                name: "shells".into(),
                data: serde_json::json!({"background_all": true}),
            });
        }
        if subagent {
            self.send(Op::CommandInput {
                name: "subagents".into(),
                data: serde_json::json!({"background_all": true}),
            });
        }
        bash || subagent
    }

    fn backfill(&mut self, inputs: &[QueuedInput]) {
        let mode = self.backfills.pop_front().unwrap_or(Backfill::Merge);
        let mut drafts: Vec<Draft> = inputs
            .iter()
            .map(|input| {
                self.drafts.remove(&input.submission_id).map_or_else(
                    || {
                        let (text, images) = parts(&input.content);
                        Draft::from_parts(&text, images)
                    },
                    |(draft, _)| draft,
                )
            })
            .collect();
        if drafts.is_empty() {
            return;
        }
        if mode == Backfill::Merge {
            drafts.push(self.composer.draft());
        }
        self.composer.restore(Draft::join(drafts));
        self.browsing = None;
        self.refresh_mention();
    }

    fn try_submit_command(&mut self, text: &str, has_images: bool) -> bool {
        if has_images && !(self.refilled && text.trim() == "/rewind detach") {
            return false;
        }
        let Some((command, arguments)) = commands::parse(&self.commands, text) else {
            return false;
        };
        let (name, action, arguments) = (
            command.info.name.clone(),
            command.action.clone(),
            arguments.to_owned(),
        );
        self.follow_main_view();
        self.remember(text);
        self.composer.clear();
        self.resource_picker = None;
        self.clear_saved_refill();
        self.refilled = false;
        if let Some(warning) = self.command_usage.record(&name) {
            self.notice = Some(warning);
        }
        self.run_command(name, action, arguments);
        true
    }

    fn submit_shell(&mut self, text: &str, interrupt_first: bool) {
        if self.running() && !interrupt_first {
            self.notice = Some("Shell commands run after the current turn".into());
            return;
        }
        let command = text.trim_start()[1..].trim().to_owned();
        if command.is_empty() {
            return;
        }
        self.follow_main_view();
        self.remember(text);
        self.composer.clear();
        self.resource_picker = None;
        if let Some(stash) = self.stash.take() {
            self.composer.restore(stash);
        }
        if interrupt_first {
            self.interrupt();
        }
        self.send(Op::RunShell { command });
    }

    fn submit_user_input(
        &mut self,
        text: String,
        images: Vec<(String, String)>,
        delivery: InputDelivery,
        interrupt_first: bool,
    ) {
        self.follow_main_view();
        self.refilled = false;
        self.saved_refill = false;
        self.resource_picker = None;
        let draft = self.composer.clear();
        self.remember(&text);
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(InputContent::Text { text });
        }
        content.extend(
            images
                .into_iter()
                .map(|(mime_type, data)| InputContent::Image { mime_type, data }),
        );
        let running = self.running();
        if interrupt_first {
            self.interrupt();
        }
        let id = self.send(Op::UserInput {
            content,
            delivery,
            client_id: None,
        });
        if running {
            if delivery == InputDelivery::Steer {
                self.pending_steers.insert(id.clone());
                self.steer_interrupt_guard = None;
            }
            self.drafts.insert(id, (draft, false));
        }
        if let Some(stash) = self.stash.take() {
            self.composer.restore(stash);
        }
    }

    fn submit_with(&mut self, delivery: InputDelivery, interrupt_first: bool) {
        if self.thread.is_none() {
            return;
        }
        let (text, images) = if self.refilled {
            self.composer.submission_without_image_labels()
        } else {
            self.composer.submission()
        };
        if text.trim().is_empty() && images.is_empty() {
            return;
        }
        if self.try_submit_command(&text, !images.is_empty()) {
            return;
        }
        if images.is_empty() && text.trim_start().starts_with('!') {
            self.submit_shell(&text, interrupt_first);
            return;
        }
        self.submit_user_input(text, images, delivery, interrupt_first);
    }

    fn submit(&mut self, delivery: InputDelivery) {
        self.submit_with(delivery, false);
    }

    fn ctrl_enter(&mut self) {
        if self.thread.is_none() {
            return;
        }
        if !self.running() {
            self.submit(InputDelivery::FollowUp);
        } else if !self.steering.is_empty() || !self.follow_up.is_empty() {
            self.follow_main_view();
            self.interrupt();
        } else {
            self.submit_with(InputDelivery::FollowUp, true);
        }
    }

    fn enter_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            self.composer.newline();
        } else if is_ctrl_enter(&key) {
            self.ctrl_enter();
        } else if !key.modifiers.contains(KeyModifiers::CONTROL) {
            let delivery = if self.running() && !key.modifiers.contains(KeyModifiers::ALT) {
                InputDelivery::Steer
            } else {
                InputDelivery::FollowUp
            };
            self.submit(delivery);
        }
    }

    fn remember(&mut self, text: &str) {
        let session = self
            .thread
            .as_ref()
            .map(|(id, _)| id.0.clone())
            .unwrap_or_default();
        if let Some(warning) = self.inputs.remember(text, &session) {
            self.notice = Some(warning);
        }
        self.browsing = None;
    }

    /// `/new`: a new session that keeps the model and thinking level.
    fn new_session(&mut self) {
        if let Some(model) = &self.session.model {
            self.startup = vec![Op::SetModel {
                provider: model.provider.clone(),
                model: format!("{}/{}", model.provider, model.id),
            }];
            self.startup
                .extend(self.session.thinking.map(|level| Op::SetThinking { level }));
        }
        self.switch = Some(Target::New);
    }

    fn run_command(&mut self, name: String, action: Action, arguments: String) {
        match action {
            Action::Module => self.run_module_command(name, arguments),
            Action::Builtin(builtin) => self.run_builtin(builtin, arguments),
        }
    }

    fn run_builtin(&mut self, builtin: Builtin, arguments: String) {
        match builtin {
            Builtin::Model => {
                let choices = select::models(
                    &self.models,
                    self.session.model.as_ref(),
                    self.session.thinking,
                );
                let meta = format!("{} models", choices.len());
                self.choose("Model", meta, choices, &arguments);
            }
            Builtin::Thinking => self.open_thinking_picker(&arguments),
            Builtin::Statusline => {
                self.picker = Some(StatusPicker::new(&self.status_line));
            }
            Builtin::Theme => {
                self.theme_picker = Some(crate::theme_picker::ThemePicker::new(
                    crate::theme_picker::catalog(self.themes_dir.as_deref()),
                    &self.theme_name,
                    &self.theme,
                ));
            }
            Builtin::Resume => {
                self.generation += 1;
                self.resume = Some(Resume::new(
                    self.generation,
                    false,
                    self.cwd.clone(),
                    self.home.clone(),
                    now_ms(),
                ));
            }
            Builtin::Queue => self.run_queue_command(&arguments),
            Builtin::New
            | Builtin::Reload
            | Builtin::Help
            | Builtin::Trust
            | Builtin::Quit
            | Builtin::Retry
            | Builtin::Compact => self.run_session_command(builtin, arguments),
        }
    }

    fn open_thinking_picker(&mut self, arguments: &str) {
        if arguments.is_empty() && !self.thinking_supported() {
            self.notice = Some("Current model does not support thinking levels.".into());
            return;
        }
        let levels = self
            .session
            .model
            .as_ref()
            .map_or_else(|| vec![ThinkingLevel::Off], |m| m.thinking_levels.clone());
        let choices = select::thinking(&levels, self.session.thinking);
        let meta = self
            .session
            .model
            .as_ref()
            .map_or_else(String::new, |m| m.id.clone());
        self.choose("Thinking", meta, choices, arguments);
    }

    fn run_retry_command(&mut self, arguments: &str) {
        if !arguments.is_empty() {
            self.notice = Some("Usage: /retry".into());
        } else if self.prompt.is_some() {
            self.notice = Some("Finish the current interaction before retrying.".into());
        } else {
            self.send(Op::Retry);
        }
    }

    fn run_queue_command(&mut self, arguments: &str) {
        if arguments.trim() == "resume" {
            self.send(Op::SetQueuePaused { paused: false });
        } else {
            self.notice = Some("Usage: /queue resume".into());
        }
    }

    fn show_commands_help(&mut self) {
        let availability = self.command_availability();
        let visible: Vec<_> = self
            .commands
            .iter()
            .filter(|c| availability.allows(c))
            .collect();
        let width = visible
            .iter()
            .map(|c| wrap::width(&c.info.name) + 1)
            .max()
            .unwrap_or(0);
        let mut text: Vec<String> = visible
            .iter()
            .map(|c| {
                format!(
                    "{:<width$}  {}",
                    format!("/{}", c.info.name),
                    c.info.description
                )
            })
            .collect();
        text.push("? on an empty draft shows the keyboard shortcuts".into());
        self.transcript.info("Commands".into(), text.join("\n"));
    }

    fn run_session_command(&mut self, builtin: Builtin, arguments: String) {
        match builtin {
            Builtin::Compact => {
                self.send(Op::Compact {
                    instructions: (!arguments.is_empty()).then_some(arguments),
                });
            }
            Builtin::Retry => self.run_retry_command(&arguments),
            Builtin::Trust => self.trust = Some(arguments),
            Builtin::New => self.new_session(),
            Builtin::Reload => self.switch = Some(Target::Reload),
            Builtin::Quit => self.quit = true,
            Builtin::Help => self.show_commands_help(),
            Builtin::Model
            | Builtin::Thinking
            | Builtin::Statusline
            | Builtin::Theme
            | Builtin::Resume
            | Builtin::Queue => {}
        }
    }

    fn run_module_command(&mut self, name: String, arguments: String) {
        if name == "permissions" && arguments.is_empty() {
            self.choose(
                "Permissions",
                String::new(),
                select::permissions(self.permission),
                "",
            );
            return;
        }
        if name == "fork" {
            self.clear_typeahead();
        }
        self.pick(Op::RunCommand { name, arguments });
    }

    fn close_prompt(&mut self, now: Instant) {
        self.prompt = None;
        self.resume_activity(now);
    }

    fn resume_activity(&mut self, now: Instant) {
        if self.prompt.is_none()
            && !self.retry_waiting
            && let Some(paused) = self.paused.take()
            && let Some(started) = &mut self.started
        {
            *started += now - paused;
        }
    }

    fn choose(
        &mut self,
        title: &'static str,
        meta: String,
        choices: Vec<select::Choice>,
        query: &str,
    ) {
        match Select::open(title, meta, choices, query) {
            Ok(ops) => ops.into_iter().for_each(|op| self.pick(op)),
            Err(select) => self.select = Some(select),
        }
    }

    /// A picked model, thinking level or permission mode also becomes the default for new
    /// sessions, whether picked from a list or typed as an argument.
    fn pick(&mut self, op: Op) {
        match &op {
            Op::SetModel { model, .. } => self.save_model = Some(model.clone()),
            Op::SetThinking { level } => {
                self.save_thinking = Some(status::thinking_name(*level).into());
            }
            // The permissions module switches on exactly these arguments.
            Op::RunCommand { name, arguments } if name == "permissions" => {
                if let mode @ ("rules" | "auto" | "yolo") = arguments.trim() {
                    self.save_permission_mode = Some(mode.into());
                }
            }
            _ => {}
        }
        self.send(op);
    }

    /// The `/` menu, while the draft is a single `/word`. An unedited recall stays
    /// out of it so Up and Down keep browsing history.
    fn refresh_menu(&mut self) {
        let text = self.composer.text();
        let recalled = self
            .browsing
            .is_some_and(|(_, revision)| revision == self.composer.revision());
        let query = text
            .trim_start()
            .strip_prefix('/')
            .filter(|_| !recalled && self.composer.cursor() > text.len() - text.trim_start().len())
            .filter(|rest| !rest.contains(char::is_whitespace) && !rest.contains('/'));
        let Some(query) = query else {
            self.menu = None;
            self.menu_dismissed = None;
            return;
        };
        if self.menu_dismissed.as_deref() == Some(text) {
            self.menu = None;
            return;
        }
        self.menu_dismissed = None;
        let matches = commands::search_available(
            &self.commands,
            query,
            &self.command_usage,
            self.command_availability(),
        );
        let selected = self
            .menu
            .as_ref()
            .map_or(0, |menu| menu.selected)
            .min(matches.len().saturating_sub(1));
        self.menu = Some(Menu { matches, selected });
    }

    fn thinking_supported(&self) -> bool {
        commands::supports_thinking(
            self.session
                .model
                .as_ref()
                .map(|model| model.thinking_levels.as_slice()),
        )
    }

    fn command_availability(&self) -> commands::Availability {
        commands::Availability {
            thinking: self.thinking_supported(),
            retry: self.retry_available || self.retry_countdown.is_some(),
            queue_paused: self.queue_pause.is_some(),
        }
    }

    fn can_double_escape(&self) -> bool {
        self.commands
            .iter()
            .any(|command| command.info.name == "rewind")
            && self.focused
            && self.steering.is_empty()
            && self.follow_up.is_empty()
            && (!self.composer.is_empty() || self.has_turns)
    }

    pub(super) fn refresh_popups(&mut self) {
        self.refresh_mention();
        self.refresh_menu();
        self.refresh_arg_menu();
    }

    pub(super) fn refresh_arg_menu(&mut self) {
        let text = self.composer.text();
        let recalled = self
            .browsing
            .is_some_and(|(_, revision)| revision == self.composer.revision());
        if self.menu.is_some() || self.mention.is_some() || recalled {
            self.arg_menu = None;
            if self.arg_menu_dismissed.as_deref() != Some(text) {
                self.arg_menu_dismissed = None;
            }
            return;
        }
        if self.arg_menu_dismissed.as_deref() == Some(text) {
            self.arg_menu = None;
            return;
        }
        self.arg_menu_dismissed = None;
        let levels = self
            .session
            .model
            .as_ref()
            .map(|model| model.thinking_levels.as_slice());
        let Some(completion) = commands::argument_completion(
            &self.commands,
            text,
            self.composer.cursor(),
            &self.models,
            levels,
        ) else {
            self.arg_menu = None;
            return;
        };
        let previous = self
            .arg_menu
            .as_ref()
            .and_then(|menu| menu.completion.choices.get(menu.selected))
            .map(|choice| choice.value.as_str());
        let selected = previous
            .and_then(|value| completion.choices.iter().position(|c| c.value == value))
            .unwrap_or(0);
        self.arg_menu = Some(ArgMenu {
            completion,
            selected,
        });
    }

    fn accept_arg_menu(&mut self) -> Option<Exit> {
        let menu = self.arg_menu.take()?;
        let choice = menu.completion.choices.get(menu.selected)?;
        self.composer
            .replace_text(menu.completion.range, &choice.value);
        self.arg_menu_dismissed = Some(self.composer.text().to_owned());
        Some(Exit::Running)
    }

    fn move_arg_menu(&mut self, key: &KeyEvent) -> bool {
        let Some(menu) = self.arg_menu.as_mut() else {
            return false;
        };
        step_selection(key, &mut menu.selected, menu.completion.choices.len())
    }

    fn run_arg_menu(&mut self) -> Option<Exit> {
        self.accept_arg_menu()?;
        self.submit(InputDelivery::FollowUp);
        Some(if std::mem::take(&mut self.quit) {
            Exit::Quit
        } else {
            Exit::Running
        })
    }

    fn arg_menu_key(&mut self, key: &KeyEvent) -> Option<Exit> {
        self.arg_menu.as_ref()?;
        if self.move_arg_menu(key) {
            return Some(Exit::Running);
        }
        match key.code {
            KeyCode::Tab if key.modifiers.is_empty() => self.accept_arg_menu(),
            KeyCode::Enter if key.modifiers.is_empty() => self.run_arg_menu(),
            KeyCode::Esc => {
                self.arg_menu_dismissed = Some(self.composer.text().to_owned());
                self.arg_menu = None;
                Some(Exit::Running)
            }
            _ => None,
        }
    }

    fn move_menu(&mut self, key: &KeyEvent) -> bool {
        let Some(menu) = self.menu.as_mut() else {
            return false;
        };
        step_selection(key, &mut menu.selected, menu.matches.len())
    }

    fn selected_menu_command(&self) -> Option<String> {
        let menu = self.menu.as_ref()?;
        menu.matches
            .get(menu.selected)
            .map(|index| self.commands[*index].info.name.clone())
    }

    fn complete_menu(&mut self) {
        if let Some(name) = self.selected_menu_command() {
            self.notice = self
                .commands
                .iter()
                .find(|command| command.info.name == name)
                .and_then(|command| command.info.argument_hint.as_ref())
                .map(|hint| format!("/{name} {hint}"));
            self.composer.set_text(&format!("/{name} "));
        }
        self.menu = None;
    }

    fn run_menu(&mut self) -> Option<Exit> {
        let name = self.selected_menu_command()?;
        self.composer.set_text(&format!("/{name}"));
        self.menu = None;
        self.submit(InputDelivery::FollowUp);
        Some(if std::mem::take(&mut self.quit) {
            Exit::Quit
        } else {
            Exit::Running
        })
    }

    /// Menu keys come before queueing: Tab completes, Enter runs the selection.
    fn menu_key(&mut self, key: &KeyEvent) -> Option<Exit> {
        self.menu.as_ref()?;
        if self.move_menu(key) {
            return Some(Exit::Running);
        }
        match key.code {
            KeyCode::Tab if key.modifiers.is_empty() => {
                self.complete_menu();
                Some(Exit::Running)
            }
            KeyCode::Enter if key.modifiers.is_empty() => self.run_menu(),
            KeyCode::Esc => {
                self.menu_dismissed = Some(self.composer.text().to_owned());
                self.menu = None;
                Some(Exit::Running)
            }
            _ => None,
        }
    }

    fn interrupt(&mut self) {
        if self.goal_status.is_some() {
            self.send(Op::InterruptIdle);
        }
        if let Some(turn_id) = self.turn.clone() {
            self.send(Op::Interrupt { turn_id });
            self.interrupting = true;
        }
    }

    fn retract(&mut self, message_ids: Vec<MessageId>, mode: Backfill) {
        if !message_ids.is_empty() {
            for input in &self.steering {
                if message_ids.contains(&input.message_id) {
                    self.pending_steers.remove(&input.submission_id);
                }
            }
            self.send(Op::Retract { message_ids });
            self.backfills.push_back(mode);
        }
    }

    fn ids(queue: &[QueuedInput]) -> Vec<MessageId> {
        queue.iter().map(|input| input.message_id.clone()).collect()
    }

    fn escape_running(&mut self, now: Instant) {
        if self.interrupting {
            let ids = [Self::ids(&self.steering), Self::ids(&self.follow_up)].concat();
            self.retract(ids, Backfill::Merge);
            return;
        }
        if self.try_ignore_steer_interrupt(now) {
            return;
        }
        if self.steering.is_empty() {
            self.retract(Self::ids(&self.follow_up), Backfill::Merge);
        }
        self.interrupt();
    }

    /// The `input.md` Esc rules: pending steering is applied by interrupting; without it the
    /// follow-ups come back to the draft; a second Esc while waiting restores the steering too.
    fn escape(&mut self, armed: Option<Armed>, now: Instant) {
        if self.running() {
            self.escape_running(now);
        } else if self.composer.text().trim_start().starts_with('!') {
            self.composer.discard();
            self.browsing = None;
        } else if self.can_double_escape() {
            if self.composer.escape(now) {
                if self.composer.is_empty() {
                    self.send(Op::RunCommand {
                        name: "rewind".into(),
                        arguments: String::new(),
                    });
                } else {
                    self.composer.discard();
                    self.browsing = None;
                }
            }
        } else if !self.composer.is_empty() {
            if armed == Some(Armed::Clear) {
                self.composer.discard();
                self.browsing = None;
            } else {
                self.armed = Some(Armed::Clear);
                self.notice = Some("Press Esc again to clear the draft".into());
            }
        }
    }

    fn retract_newest(&mut self) {
        if let Some(input) = self.follow_up.last() {
            let id = input.message_id.clone();
            self.retract(vec![id], Backfill::Replace);
        }
    }

    fn stash(&mut self) {
        let current = self.composer.clear();
        let previous = self.stash.take();
        if !current.is_empty() {
            self.stash = Some(current);
        }
        if let Some(previous) = previous {
            self.composer.restore(previous);
        }
        self.browsing = None;
    }

    fn content_width(&self) -> usize {
        self.width.saturating_sub(wrap::width(MARKER)).max(1)
    }

    fn browsable(&self) -> bool {
        self.composer.is_empty()
            || self.browsing.is_some_and(|(_, revision)| {
                revision == self.composer.revision() && self.composer.at_boundary()
            })
    }

    fn recall(&mut self, index: Option<usize>) {
        match index.and_then(|i| self.inputs.entries().get(i).cloned().map(|text| (i, text))) {
            Some((index, text)) => {
                self.composer.restore_parts(&text, vec![], &self.resources);
                self.browsing = Some((index, self.composer.revision()));
            }
            None => {
                self.composer.clear();
                self.browsing = None;
            }
        }
    }

    fn up(&mut self) {
        let previous = match self.browsing {
            Some((index, _)) => index.checked_sub(1),
            None => self.inputs.entries().len().checked_sub(1),
        };
        if self.browsable() && previous.is_some() {
            self.recall(previous);
        } else if !self.composer.vertical(self.content_width(), true) {
            self.composer.buffer_start();
        }
    }

    fn down(&mut self) {
        if let Some((index, _)) = self.browsing.filter(|_| self.browsable()) {
            self.recall(Some(index + 1));
        } else if !self.composer.vertical(self.content_width(), false) {
            self.composer.buffer_end();
        }
    }

    fn active_mention_token(&mut self) -> Option<(std::ops::Range<usize>, String, bool)> {
        let recalled = self
            .browsing
            .is_some_and(|(_, revision)| revision == self.composer.revision());
        if recalled {
            self.mention = None;
            return None;
        }
        let Some((range, query, skills)) = self.composer.resource_token() else {
            self.mention = None;
            self.dismissed = None;
            return None;
        };
        let token = self.composer.text()[range.clone()].to_owned();
        if self.dismissed.as_ref() == Some(&(range.start, token)) {
            self.mention = None;
            return None;
        }
        self.dismissed = None;
        Some((range, query, skills))
    }

    fn extend_file_matches(&mut self, query: &str, matches: &mut Vec<Match>) {
        let (root, prefix, query) = mentions::scope(&self.cwd, query, self.home.as_deref());
        if self.index_root.as_ref().is_some_and(|old| old != &root) {
            self.release_index();
        }
        self.index_root = Some(root);
        if self.index.is_none() && self.index_state == IndexState::Idle {
            self.index_state = IndexState::Requested;
        }
        if let Some(index) = &mut self.index {
            index.query(&query, &prefix);
            matches.extend(index.rows());
        }
    }

    fn resolve_mention_selection(
        &self,
        previous: Option<&Mention>,
        matches: &mut Vec<Match>,
    ) -> usize {
        let Some(old) = previous
            .filter(|m| m.navigated)
            .and_then(|m| m.matches.get(m.selected))
        else {
            return 0;
        };
        matches
            .iter()
            .position(|m| {
                m.path == old.path
                    && m.resource.as_ref().map(|r| &r.id) == old.resource.as_ref().map(|r| &r.id)
            })
            .unwrap_or_else(|| {
                // A streamed ranking can push the chosen file beyond the visible results.
                if old.resource.is_none() && self.index.is_some() {
                    let at = previous.map_or(0, |m| m.selected).min(matches.len());
                    matches.insert(at, old.clone());
                    at
                } else {
                    0
                }
            })
    }

    fn catalog_matches(
        &self,
        query: &str,
        skills: bool,
        picker_kind: Option<tiechui_protocol::ResourceKind>,
    ) -> Vec<Match> {
        let mode = if picker_kind.is_some() {
            mentions::Mode::All
        } else {
            self.search_mode
        };
        let mut matches = mentions::catalog(&self.resources, query, mode, skills);
        if let Some(kind) = picker_kind {
            matches.retain(|m| m.resource.as_ref().is_some_and(|r| r.kind == kind));
        }
        matches
    }

    fn refresh_mention(&mut self) {
        let Some((range, query, skills)) = self.active_mention_token() else {
            return;
        };
        let previous = self
            .mention
            .take()
            .filter(|m| m.range.start == range.start && m.skills == skills);
        if previous.is_none() {
            self.search_mode = mentions::Mode::default();
        }
        let picker_kind = self.resource_picker.as_ref().map(|(_, kind)| *kind);
        let mut matches = self.catalog_matches(&query, skills, picker_kind);
        if skills && matches.is_empty() && query.starts_with(|c: char| c.is_ascii_digit()) {
            return;
        }
        if !skills && picker_kind.is_none() {
            self.extend_file_matches(&query, &mut matches);
        }
        let previous = previous.filter(|m| m.query == query);
        let navigated = previous.as_ref().is_some_and(|m| m.navigated);
        let selected = self.resolve_mention_selection(previous.as_ref(), &mut matches);
        self.mention = Some(Mention {
            query,
            range,
            matches,
            selected,
            skills,
            navigated,
        });
    }

    pub fn searching(&self) -> bool {
        self.mention.is_some() && self.index.as_ref().is_some_and(Index::pending)
    }

    pub fn search_step(&mut self) {
        if let Some(index) = &mut self.index {
            index.tick();
        }
        self.refresh_mention();
    }

    fn resource_picker_key(&mut self, key: &KeyEvent) -> Option<()> {
        self.resource_picker.as_ref()?;
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            self.close_resource_picker();
            return Some(());
        }
        if self.mention.is_none()
            && !is_ctrl_enter(key)
            && matches!(key.code, KeyCode::Enter | KeyCode::Tab)
        {
            return Some(());
        }
        None
    }

    fn move_mention(&mut self, key: &KeyEvent) -> bool {
        let Some(mention) = self.mention.as_mut() else {
            return false;
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let count = mention.matches.len().max(1);
        if key.code == KeyCode::Up || (control && key.code == KeyCode::Char('p')) {
            mention.selected = (mention.selected + count - 1) % count;
            mention.navigated = true;
            true
        } else if key.code == KeyCode::Down || (control && key.code == KeyCode::Char('n')) {
            mention.selected = (mention.selected + 1) % count;
            mention.navigated = true;
            true
        } else {
            false
        }
    }

    fn prepare_mention_range(&mut self, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
        if self.resource_picker.is_none() {
            return range;
        }
        self.close_resource_picker();
        let at = self.composer.cursor();
        if at > 0 && !self.composer.text()[..at].ends_with(char::is_whitespace) {
            self.composer.insert(" ");
        }
        let at = self.composer.cursor();
        at..at
    }

    fn insert_mention_match(
        &mut self,
        chosen: Match,
        range: std::ops::Range<usize>,
        key_code: KeyCode,
    ) {
        if let Some(resource) = chosen.resource {
            let sigil = if resource.kind == tiechui_protocol::ResourceKind::Skill {
                '$'
            } else {
                '@'
            };
            self.composer.replace_reference(
                range,
                format!("{sigil}{}", resource.name),
                resource.reference,
            );
            self.mention = None;
            return;
        }
        let text = mentions::insertion(&chosen.path);
        if chosen.path.ends_with('/') && key_code == KeyCode::Tab {
            self.composer.complete_path(range, &text);
            if text.ends_with('"') {
                self.composer.left();
            }
            self.refresh_mention();
            return;
        }
        self.composer.replace_reference(range, text.clone(), text);
        self.mention = None;
    }

    fn accept_mention(&mut self, key_code: KeyCode) -> Option<()> {
        let (chosen, range) = {
            let mention = self.mention.as_ref()?;
            (
                mention.matches.get(mention.selected).cloned(),
                mention.range.clone(),
            )
        };
        let Some(chosen) = chosen else {
            return (key_code == KeyCode::Tab || self.resource_picker.is_some()).then_some(());
        };
        let range = self.prepare_mention_range(range);
        self.insert_mention_match(chosen, range, key_code);
        Some(())
    }

    fn cycle_mention_search_mode(&mut self, skills: bool) -> Option<()> {
        if skills || self.resource_picker.is_some() {
            return None;
        }
        self.search_mode = self.search_mode.cycle();
        self.refresh_mention();
        Some(())
    }

    /// Popup keys take precedence over queueing; `None` lets the key through.
    fn mention_key(&mut self, key: &KeyEvent) -> Option<()> {
        if self.resource_picker_key(key).is_some() {
            return Some(());
        }
        let skills = self.mention.as_ref()?.skills;
        if self.move_mention(key) {
            return Some(());
        }
        match key.code {
            KeyCode::BackTab => self.cycle_mention_search_mode(skills),
            KeyCode::Tab | KeyCode::Enter if key.modifiers.is_empty() => {
                self.accept_mention(key.code)
            }
            KeyCode::Esc => {
                self.dismiss();
                Some(())
            }
            _ => None,
        }
    }

    fn close_resource_picker(&mut self) {
        if let Some((draft, _)) = self.resource_picker.take() {
            self.composer.restore(draft);
        }
        self.mention = None;
        self.dismissed = None;
    }

    fn dismiss(&mut self) {
        self.dismissed = self
            .composer
            .resource_token()
            .map(|(range, _, _)| (range.start, self.composer.text()[range].to_owned()));
        self.mention = None;
    }

    pub fn key(&mut self, key: KeyEvent) -> Exit {
        self.key_at(key, Instant::now())
    }

    pub fn context_open(&self) -> bool {
        self.has_fullscreen_panel()
    }

    pub fn take_copy(&mut self) -> Option<String> {
        self.sync_selection_surface();
        self.selection
            .take_copy()
            .or_else(|| self.composer_copy.take())
            .or_else(|| self.side.as_mut().and_then(crate::btw::Panel::take_copy))
    }

    fn panel_surface(&self) -> Option<u64> {
        if self.shells_visible && self.shells.is_some() {
            Some(1)
        } else if self.agents_visible && self.agents.is_some() {
            Some(2)
        } else if self.side_visible && self.side.is_some() {
            Some(3 | (self.side_epoch << 3))
        } else if self.context_panel.is_some() {
            Some(4 | (self.context_epoch << 3))
        } else {
            self.resume
                .as_ref()
                .map(|resume| 5 | (u64::from(resume.full_view()) << 3) | (self.generation << 4))
        }
    }

    fn active_surface(&self) -> Option<crate::selection::Surface> {
        use crate::selection::{DocSource, Surface};
        if let Some(id) = self.panel_surface() {
            Some(Surface::Panel(id))
        } else if self.pager.is_some() {
            Some(Surface::Doc(DocSource::Pager))
        } else {
            self.fullscreen.then_some(Surface::Doc(DocSource::Main))
        }
    }

    fn active_doc_source(&self) -> Option<crate::selection::DocSource> {
        match self.active_surface() {
            Some(crate::selection::Surface::Doc(source)) => Some(source),
            _ => None,
        }
    }

    fn sync_selection_surface(&mut self) {
        if self.selection.active() && self.selection.surface() != self.active_surface() {
            self.selection.clear();
        }
    }

    fn main_viewport_for(
        available: usize,
        rows: usize,
        following: bool,
    ) -> crate::selection::Viewport {
        let hint = !following && available > 0;
        crate::selection::Viewport {
            top: 0,
            height: available.saturating_sub(usize::from(hint)),
            rows,
        }
    }

    fn doc_metrics(
        &self,
        source: crate::selection::DocSource,
    ) -> (crate::selection::Viewport, usize, usize) {
        let doc_len = self.selection.doc_len();
        match source {
            crate::selection::DocSource::Main => {
                let vp = Self::main_viewport_for(
                    self.main_body_height,
                    self.height,
                    self.main_view.following(),
                );
                (
                    vp,
                    self.main_view.offset(),
                    doc_len.saturating_sub(vp.height),
                )
            }
            crate::selection::DocSource::Pager => {
                let vp = self.pager.as_ref().map_or_else(
                    || Pager::body_viewport(self.height),
                    |pager| pager.current_viewport(self.height),
                );
                let offset = self.pager.as_ref().map_or(0, Pager::offset);
                (vp, offset, doc_len.saturating_sub(vp.height))
            }
        }
    }

    fn sync_main_scroll(
        main_view: &mut Pager,
        available: usize,
        rows: usize,
        doc_len: usize,
        step: impl FnOnce(&mut Pager),
    ) -> (crate::selection::Viewport, usize) {
        let vp = Self::main_viewport_for(available, rows, main_view.following());
        main_view.sync(doc_len, vp.height);
        step(main_view);
        let vp = Self::main_viewport_for(available, rows, main_view.following());
        main_view.sync(doc_len, vp.height);
        (vp, main_view.offset())
    }

    fn scroll_doc(
        &mut self,
        source: crate::selection::DocSource,
        delta: isize,
        doc_len: usize,
    ) -> (crate::selection::Viewport, usize) {
        match source {
            crate::selection::DocSource::Main => Self::sync_main_scroll(
                &mut self.main_view,
                self.main_body_height,
                self.height,
                doc_len,
                |view| view.scroll(delta),
            ),
            crate::selection::DocSource::Pager => {
                let Some(pager) = &mut self.pager else {
                    return (Pager::body_viewport(self.height), 0);
                };
                let vp = pager.current_viewport(self.height);
                pager.sync(doc_len, vp.height);
                pager.scroll(delta);
                (vp, pager.offset())
            }
        }
    }

    pub fn autoscrolling(&self) -> bool {
        let Some(source) = self
            .active_doc_source()
            .filter(|&s| self.selection.doc_source() == Some(s))
        else {
            return false;
        };
        let (vp, offset, max_offset) = self.doc_metrics(source);
        self.selection
            .autoscroll_step(vp, offset, max_offset)
            .is_some()
    }

    pub fn autoscroll_tick(&mut self) -> bool {
        let Some(source) = self
            .active_doc_source()
            .filter(|&s| self.selection.doc_source() == Some(s))
        else {
            return false;
        };
        let (vp, offset, max_offset) = self.doc_metrics(source);
        let Some(delta) = self.selection.autoscroll_step(vp, offset, max_offset) else {
            return false;
        };
        let doc_len = self.selection.doc_len();
        let (new_vp, new_offset) = self.scroll_doc(source, delta, doc_len);
        if new_offset == offset && new_vp == vp {
            return false;
        }
        self.selection.apply_autoscroll(new_vp, new_offset);
        self.sync_follow_state();
        true
    }

    pub fn copy_finished(&mut self, chars: usize, sent: bool, now: Instant) {
        let unit = if chars == 1 { "char" } else { "chars" };
        let hint = if sent {
            Span::styled(
                format!("✓ Sent {chars} {unit} to clipboard"),
                self.theme.success.add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                format!("Selection too long to copy ({chars} {unit})"),
                self.theme.warning.add_modifier(Modifier::BOLD),
            )
        };
        self.copy_hint = Some((hint, now + Duration::from_secs(2)));
    }

    pub fn copy_hint_pending(&self) -> bool {
        self.copy_hint.is_some()
    }

    pub fn expire_copy_hint(&mut self, now: Instant) {
        if self
            .copy_hint
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.copy_hint = None;
        }
    }

    fn paint_copy_hint(&mut self, lines: &mut [Line<'static>]) {
        self.expire_copy_hint(Instant::now());
        if let Some((hint, _)) = &self.copy_hint
            && let Some(footer) = lines.last_mut()
        {
            *footer = wrap::fit(vec![Span::raw("  "), hint.clone()], self.width, false);
        }
    }

    fn has_bottom_modal(&self) -> bool {
        self.prompt.is_some()
            || self.select.is_some()
            || self.picker.is_some()
            || self.theme_picker.is_some()
    }

    fn follow_pill_blocked(&self) -> bool {
        self.selection.active()
            || self.has_inline_popup()
            || self.has_bottom_modal()
            || self.has_fullscreen_panel()
    }

    fn follow_pill_visible(&self) -> bool {
        self.fullscreen
            && !self.main_view.following()
            && self.main_body_height > 0
            && !self.follow_pill_blocked()
    }

    fn follow_main_view(&mut self) {
        self.main_view.scroll(isize::MAX);
        self.main_view.follow();
        self.follow.reset();
    }

    fn sync_follow_state(&mut self) {
        if !self.selection.active() {
            self.follow.sync_following(self.main_view.following());
        }
        if !self.follow_pill_visible() {
            self.follow.hide();
        }
    }

    fn note_transcript_activity(&mut self, before: u64) {
        if self.fullscreen
            && !self.main_view.following()
            && self.transcript.content_revision() != before
        {
            self.follow.mark_unseen();
        }
    }

    fn handle_follow_mouse(
        &mut self,
        event: crossterm::event::MouseEvent,
        source: crate::selection::DocSource,
    ) -> bool {
        let visible = source == crate::selection::DocSource::Main && self.follow_pill_visible();
        match self.follow.mouse(event, visible) {
            follow_control::MouseOutcome::Pass => false,
            follow_control::MouseOutcome::Handled => {
                self.composer.reset_escape();
                true
            }
            follow_control::MouseOutcome::Activate => {
                self.composer.reset_escape();
                self.follow_main_view();
                true
            }
        }
    }

    pub fn mouse(&mut self, event: crossterm::event::MouseEvent) {
        self.mouse_at(event, Instant::now());
    }

    pub fn mouse_at(&mut self, event: crossterm::event::MouseEvent, now: Instant) {
        self.sync_selection_surface();
        let Some(surface) = self.active_surface() else {
            self.follow.hide();
            return;
        };
        self.pointer = Some((usize::from(event.row), usize::from(event.column)));
        match surface {
            crate::selection::Surface::Doc(source) => self.mouse_doc(event, source, now),
            crate::selection::Surface::Panel(id) => {
                self.follow.hide();
                self.mouse_panel(id, event, now);
            }
        }
    }

    fn mouse_main_doc(
        &mut self,
        event: crossterm::event::MouseEvent,
        now: Instant,
    ) -> crate::selection::MouseAction {
        use crate::selection::{DocSource, DocView};
        use crossterm::event::{MouseButton, MouseEventKind};
        let available = self.main_body_height;
        let height = self.height;
        let doc_len = self.selection.doc_len();
        let vp = Self::main_viewport_for(available, height, self.main_view.following());
        let view = DocView {
            source: DocSource::Main,
            viewport: vp,
            offset: self.main_view.offset(),
        };
        let epoch = self.epoch;
        let copy_on_select = self.copy_on_select;
        let (transcript, main_view) = (&mut self.transcript, &mut self.main_view);
        let action = self.selection.doc_mouse(
            event,
            now,
            copy_on_select,
            view,
            || {
                let tail = transcript.retained_live(now - epoch, now);
                let retained = transcript.retained();
                let mut doc = Vec::with_capacity(retained.len() + tail.len());
                doc.extend_from_slice(retained);
                doc.extend(tail);
                doc
            },
            |delta| {
                Self::sync_main_scroll(main_view, available, height, doc_len, |view| {
                    view.scroll(delta);
                })
            },
        );
        if event.kind == MouseEventKind::Down(MouseButton::Left)
            && self.selection.doc_source() == Some(DocSource::Main)
        {
            self.main_view.freeze(self.selection.doc_len(), vp.height);
        }
        action
    }

    fn mouse_pager_doc(
        &mut self,
        event: crossterm::event::MouseEvent,
        now: Instant,
    ) -> Option<crate::selection::MouseAction> {
        use crate::selection::{DocSource, DocView};
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut pager = self.pager.take()?;
        let vp = pager.current_viewport(self.height);
        let view = DocView {
            source: DocSource::Pager,
            viewport: vp,
            offset: pager.offset(),
        };
        let width = self.width;
        let copy_on_select = self.copy_on_select;
        self.cache_expanded(width);
        let (transcript, expanded) = (&self.transcript, &self.expanded.2);
        let action = self.selection.doc_mouse(
            event,
            now,
            copy_on_select,
            view,
            || {
                let live = transcript.expanded_live(width);
                let mut doc = Vec::with_capacity(expanded.len() + live.len());
                doc.extend_from_slice(expanded);
                doc.extend(live);
                doc
            },
            |delta| {
                pager.scroll(delta);
                (vp, pager.offset())
            },
        );
        if event.kind == MouseEventKind::Down(MouseButton::Left)
            && self.selection.doc_source() == Some(DocSource::Pager)
        {
            pager.freeze(self.selection.doc_len(), vp.height);
        }
        self.pager = Some(pager);
        Some(action)
    }

    fn mouse_doc_scroll_pass(&mut self, kind: crossterm::event::MouseEventKind) {
        use crossterm::event::MouseEventKind;
        let delta = match kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => return,
        };
        self.composer.reset_escape();
        if let Some(pager) = &mut self.pager {
            pager.scroll(delta);
        } else {
            self.main_view.scroll(delta);
        }
    }

    fn composer_mouse_coords(
        rect: &ComposerRect,
        event: crossterm::event::MouseEvent,
    ) -> (usize, isize, usize) {
        let row = usize::from(event.row);
        let col = usize::from(event.column);
        let row_offset = (row as isize - rect.rows.start as isize) + rect.first_visible as isize;
        let mut content_col = col.saturating_sub(rect.indent);
        if rect.shell_stripped_first_row && row_offset == 0 {
            content_col = content_col.saturating_add(1);
        }
        (row, row_offset, content_col)
    }

    fn composer_mouse_down(
        &mut self,
        rect: &ComposerRect,
        event: crossterm::event::MouseEvent,
        row: usize,
        row_offset: isize,
        content_col: usize,
        now: Instant,
    ) -> bool {
        if event.modifiers.is_empty() && rect.rows.contains(&row) {
            self.flush_paste_burst_immediately();
            self.paste_burst.clear_window_after_non_char();
            self.selection.clear();
            self.follow.hide();
            self.composer
                .mouse_down(rect.content_width, row_offset, content_col, now);
            self.refresh_popups();
            true
        } else {
            self.composer.clear_selection();
            false
        }
    }

    fn composer_mouse_up(
        &mut self,
        rect: &ComposerRect,
        row_offset: isize,
        content_col: usize,
    ) -> bool {
        if !self.composer.is_dragging_selection() {
            return false;
        }
        if let Some(text) = self
            .composer
            .mouse_up(rect.content_width, row_offset, content_col)
            && self.copy_on_select
        {
            self.composer_copy = Some(text);
        }
        self.refresh_popups();
        true
    }

    fn handle_composer_mouse(&mut self, event: crossterm::event::MouseEvent, now: Instant) -> bool {
        use crossterm::event::{MouseButton, MouseEventKind};
        let active = self.fullscreen && !self.has_bottom_modal();
        let Some(rect) = active.then(|| self.composer_rect.clone()).flatten() else {
            self.composer.end_selection_drag();
            return false;
        };
        let (row, row_offset, content_col) = Self::composer_mouse_coords(&rect, event);
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.composer_mouse_down(&rect, event, row, row_offset, content_col, now)
            }
            MouseEventKind::Drag(MouseButton::Left) if self.composer.is_dragging_selection() => {
                self.composer
                    .mouse_drag(rect.content_width, row_offset, content_col);
                true
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.composer_mouse_up(&rect, row_offset, content_col)
            }
            _ => false,
        }
    }

    fn mouse_doc_click(
        &mut self,
        source: crate::selection::DocSource,
        pressed: crossterm::event::MouseEvent,
    ) {
        use crate::selection::DocSource;
        use crossterm::event::{MouseButton, MouseEventKind};
        self.composer.reset_escape();
        if source == DocSource::Main
            && pressed.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some(control) =
                self.control_at(usize::from(pressed.row), usize::from(pressed.column))
        {
            self.transcript.unfold(control.cell);
            self.main_view.reveal(control.start);
        }
    }

    fn mouse_doc(
        &mut self,
        event: crossterm::event::MouseEvent,
        source: crate::selection::DocSource,
        now: Instant,
    ) {
        use crate::selection::{DocSource, MouseAction};
        if source == DocSource::Main && self.handle_composer_mouse(event, now) {
            return;
        }
        if self.handle_follow_mouse(event, source) {
            return;
        }
        let action = match source {
            DocSource::Main => self.mouse_main_doc(event, now),
            DocSource::Pager => {
                let Some(action) = self.mouse_pager_doc(event, now) else {
                    return;
                };
                action
            }
        };
        match action {
            MouseAction::Handled => self.composer.reset_escape(),
            MouseAction::Click(pressed) => self.mouse_doc_click(source, pressed),
            MouseAction::Pass => self.mouse_doc_scroll_pass(event.kind),
        }
        self.sync_follow_state();
    }

    fn panel_wheel_scroll(&mut self, kind: crossterm::event::MouseEventKind) {
        use crossterm::event::MouseEventKind;
        let code = match kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollDown => KeyCode::Down,
            _ => return,
        };
        for _ in 0..3 {
            self.key_inner(KeyEvent::new(code, KeyModifiers::NONE), Instant::now());
        }
    }

    fn handle_resume_mouse(&mut self, event: crossterm::event::MouseEvent, now: Instant) -> bool {
        let Some(resume) = &mut self.resume else {
            return false;
        };
        let resume::MouseOutcome::Handled(outcome) = resume.mouse(event, now) else {
            return false;
        };
        self.selection.clear();
        self.composer.reset_escape();
        if let resume::Outcome::Pick(path) = outcome {
            self.resume = None;
            self.switch = Some(Target::Resume(path));
        }
        true
    }

    fn handle_panel_direct_mouse(
        &mut self,
        id: u64,
        event: crossterm::event::MouseEvent,
        now: Instant,
    ) -> bool {
        if self.side_visible
            && let Some(side) = &mut self.side
            && side.handle_composer_mouse(event, now, self.copy_on_select)
        {
            self.selection.clear();
            self.composer.reset_escape();
            return true;
        }
        if let Some(panel) = &mut self.context_panel
            && !panel.text_view()
        {
            self.selection.clear();
            panel.mouse(event);
            return true;
        }
        id & 7 == 5 && self.handle_resume_mouse(event, now)
    }

    fn mouse_panel(&mut self, id: u64, event: crossterm::event::MouseEvent, now: Instant) {
        use crossterm::event::MouseEventKind;
        if matches!(
            event.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            self.selection.clear();
        }
        if self.handle_panel_direct_mouse(id, event, now) {
            return;
        }
        let event = match self
            .selection
            .panel_mouse(id, event, now, self.copy_on_select)
        {
            crate::selection::MouseAction::Handled => return,
            crate::selection::MouseAction::Click(clicked) => clicked,
            crate::selection::MouseAction::Pass => event,
        };
        self.composer.reset_escape();
        self.panel_dispatch_mouse(event);
    }

    fn panel_dispatch_mouse(&mut self, event: crossterm::event::MouseEvent) {
        if self.side_visible
            && let Some(side) = &mut self.side
        {
            side.mouse(event);
        } else if let Some(panel) = &mut self.context_panel {
            panel.mouse(event);
        } else {
            self.panel_wheel_scroll(event.kind);
        }
    }

    /// The main view's control row under the pointer, including label padding.
    fn control_at(&mut self, row: usize, column: usize) -> Option<crate::transcript::Control> {
        let line = self.main_view.line(row)?;
        let on =
            crate::cells::on_control(self.transcript.retained().get(line)?, column, self.width);
        self.transcript.control(line).filter(|_| on)
    }

    pub fn focus(&mut self, focused: bool) {
        self.paste_generation += 1;
        if !focused {
            self.selection.clear();
            self.composer.clear_selection();
            if let Some(side) = &mut self.side {
                side.composer.clear_selection();
            }
            self.follow.hide();
        }
        self.focused = focused;
        self.composer.reset_escape();
    }
    pub fn escape_pending(&self) -> bool {
        self.composer.escape_pending()
    }
    pub fn expire_escape(&mut self, now: Instant) {
        self.composer.expire_escape(now);
    }
    fn refill(&mut self, content: Vec<InputContent>) {
        self.composer.reset_escape();
        let (text, images) = parts(&content);
        self.refilled = !images.is_empty();
        self.saved_refill = self.refilled;
        self.composer.clear();
        self.composer.restore_parts(&text, images, &self.resources);
        self.browsing = None;
        self.refresh_menu();
        self.refresh_arg_menu();
    }
    fn clear_saved_refill(&mut self) {
        if std::mem::take(&mut self.saved_refill) {
            self.send(Op::ClearDraft);
        }
    }
    pub fn key_at(&mut self, key: KeyEvent, now: Instant) -> Exit {
        let key = key_dispatch::normalize_ctrl_key(key);
        self.copy_hint = None;
        self.paste_generation += 1;
        if key.kind == KeyEventKind::Release
            || (key.code == KeyCode::Esc && key.kind == KeyEventKind::Repeat)
        {
            return Exit::Running;
        }
        self.composer.expire_escape(now);
        let escape_pending = self.composer.escape_pending();
        let modal = self.has_modal_overlay();
        self.sync_selection_surface();
        let selecting = self.selection.active() || self.composer.selection().is_some();
        let ready = self.escape_ready(modal, selecting);
        if key.code != KeyCode::Esc || !ready {
            self.composer.reset_escape();
        }
        if self.should_interrupt_idle_goal(modal, selecting, key, now) {
            self.send(Op::InterruptIdle);
        }
        let images = self.composer.image_count();
        let exit = self.dispatch_with_alt_escape(key, ready, escape_pending, now);
        if self.composer.image_count() < images {
            self.clear_saved_refill();
        }
        self.sync_follow_state();
        exit
    }

    fn canonical_scroll_key(key: KeyEvent) -> Option<KeyEvent> {
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) && key.modifiers.is_empty() {
            return Some(key);
        }
        let code = match key_dispatch::viewport_jump_key(key)? {
            key_dispatch::ViewportJump::Top => KeyCode::Home,
            key_dispatch::ViewportJump::Bottom => KeyCode::End,
        };
        Some(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn doc_scroll_key(&mut self, source: crate::selection::DocSource, key: KeyEvent) -> bool {
        let Some(scroll_key) = Self::canonical_scroll_key(key) else {
            return false;
        };
        let doc_len = self.selection.doc_len();
        match source {
            crate::selection::DocSource::Main => {
                Self::sync_main_scroll(
                    &mut self.main_view,
                    self.main_body_height,
                    self.height,
                    doc_len,
                    |view| {
                        view.key(scroll_key);
                    },
                );
                true
            }
            crate::selection::DocSource::Pager => {
                let height = self.height;
                let Some(pager) = &mut self.pager else {
                    return false;
                };
                let vp = pager.current_viewport(height);
                pager.sync(doc_len, vp.height);
                pager.key(scroll_key);
                true
            }
        }
    }

    fn reveal_selection_end(&mut self) {
        let (Some(source), Some(end_row)) = (self.selection.doc_source(), self.selection.end_row())
        else {
            return;
        };
        let (vp, offset, _) = self.doc_metrics(source);
        if vp.height == 0 {
            return;
        }
        let delta = if end_row < offset {
            -isize::try_from(offset - end_row).unwrap_or(isize::MAX)
        } else if end_row >= offset + vp.height {
            isize::try_from(end_row + 1 - (offset + vp.height)).unwrap_or(isize::MAX)
        } else {
            return;
        };
        let doc_len = self.selection.doc_len();
        self.scroll_doc(source, delta, doc_len);
    }

    fn handle_selection_key(&mut self, key: KeyEvent) -> bool {
        if !self.selection.active() {
            return false;
        }
        if let Some(source) = self.selection.doc_source()
            && self.doc_scroll_key(source, key)
        {
            return true;
        }
        let handled = self.selection.key(key);
        if handled
            && matches!(
                key.code,
                KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
            )
        {
            self.reveal_selection_end();
        }
        handled
    }

    fn key_inner(&mut self, key: KeyEvent, now: Instant) -> Exit {
        self.dispatch_key_pipeline(key, false, now)
    }

    pub fn clipboard_ticket(&self) -> Option<PasteTicket> {
        if self.blocks_clipboard_paste() {
            return None;
        }
        let composer = if self.side_visible {
            &self.side.as_ref()?.composer
        } else {
            &self.composer
        };
        let draft = composer.draft();
        Some(PasteTicket {
            draft,
            revision: composer.revision(),
            side_id: self
                .side
                .as_ref()
                .filter(|_| self.side_visible)
                .map(|s| s.view.id.clone()),
            side: self.side_visible,
            thread: self.thread.clone(),
            generation: self.paste_generation,
        })
    }

    fn paste_ticket_matches(ticket: &PasteTicket, current: &PasteTicket) -> bool {
        ticket.revision == current.revision
            && ticket.side_id == current.side_id
            && ticket.draft == current.draft
            && ticket.side == current.side
            && ticket.thread == current.thread
            && ticket.generation == current.generation
    }

    fn insert_clipboard_image(&mut self, mime: String, data: String) -> bool {
        let composer = if self.side_visible {
            let Some(side) = &mut self.side else {
                return false;
            };
            &mut side.composer
        } else {
            &mut self.composer
        };
        if !composer.text().trim_start().starts_with('!') {
            composer.insert_image(mime, data);
        }
        true
    }

    pub fn clipboard_received(&mut self, ticket: PasteTicket, content: Option<paste::Clipboard>) {
        let Some(current) = self.clipboard_ticket() else {
            return;
        };
        if !Self::paste_ticket_matches(&ticket, &current) {
            return;
        }
        match content {
            Some(paste::Clipboard::Image(mime, data)) => {
                if !self.insert_clipboard_image(mime, data) {
                    return;
                }
            }
            Some(paste::Clipboard::Text(text)) => self.paste(&text),
            None => self.notice = Some("Clipboard has no supported image or text".into()),
        }
        self.refresh_popups();
    }

    /// Bracketed paste: normalized, image paths become attachments, long text collapses.
    pub fn paste(&mut self, text: &str) {
        self.selection.clear();
        self.flush_paste_burst_immediately();
        self.paste_burst.clear_after_explicit_paste();
        if self.theme_picker.is_some() {
            for ch in text.chars().filter(|ch| !ch.is_control()) {
                self.key_inner(
                    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                    Instant::now(),
                );
            }
            return;
        }
        self.composer.reset_escape();
        self.paste_inner(text);
        self.sync_follow_state();
    }

    fn paste_into_panel(&mut self, text: &str) -> bool {
        if self.agents_visible || self.shells_visible {
            return true;
        }
        if self.side_visible
            && let Some(side) = &mut self.side
        {
            side.paste_with_path(text, &self.cwd);
            return true;
        }
        if let Some(panel) = &mut self.context_panel {
            panel.paste(text);
            return true;
        }
        if let Some(resume) = &mut self.resume {
            resume.paste(&paste::normalize(text));
            return true;
        }
        if let Some((_, _, prompt)) = &mut self.prompt {
            prompt.paste(&paste::normalize(text));
            return true;
        }
        false
    }

    fn paste_into_composer(&mut self, text: &str) {
        self.help = false;
        self.notice = None;
        let text = paste::normalize(text);
        if !self.composer.text().trim_start().starts_with('!') {
            let pasted_images = paste::images(&text, &self.cwd);
            if !pasted_images.is_empty() {
                for (mime_type, data) in pasted_images {
                    self.composer.insert_image(mime_type, data);
                }
                self.refresh_popups();
                return;
            }
        }
        if composer::should_collapse(&text) {
            self.composer.insert_paste(&text);
        } else if !text.is_empty() {
            self.composer.insert(&text);
        }
        self.refresh_popups();
    }

    fn paste_inner(&mut self, text: &str) {
        if !self.paste_into_panel(text) {
            self.paste_into_composer(text);
        }
    }

    fn composer_rows(&self) -> usize {
        let rows = (self.height / 2).max(1);
        if self.menu.is_some() || self.arg_menu.is_some() || self.mention.is_some() {
            rows.min(
                (self.height * 2 / 3)
                    .max(8)
                    .min(self.height)
                    .saturating_sub(5)
                    .max(1),
            )
        } else {
            rows
        }
    }

    fn rule(&self, hidden: usize, arrow: &str) -> Line<'static> {
        let label = format!(" {arrow} {hidden} more ");
        let room = self.width.saturating_sub(2 + wrap::width(&label));
        let rule = self.theme.rule(self.focused);
        if hidden == 0 || room == 0 {
            return Line::from(Span::styled("─".repeat(self.width), rule));
        }
        Line::from(vec![
            Span::styled("──", rule),
            Span::styled(label, self.theme.dim),
            Span::styled("─".repeat(room), rule),
        ])
    }

    fn preview(
        &self,
        lines: &mut Vec<Line<'static>>,
        title: &str,
        queue: &[QueuedInput],
        italic: bool,
    ) {
        if queue.is_empty() {
            return;
        }
        lines.push(Line::default());
        lines.extend(wrap::wrap(
            &[Span::raw(title.to_owned())],
            self.width,
            &[Span::raw("  "), Span::styled("• ", self.theme.dim)],
            &[Span::raw("    ")],
        ));
        let mut style = self.theme.dim;
        if italic {
            style = style.add_modifier(Modifier::ITALIC);
        }
        let inner = self.width.saturating_sub(6).max(1);
        for input in queue {
            let text = self.drafts.get(&input.submission_id).map_or_else(
                || parts(&input.content).0,
                |(draft, _)| draft.text().to_owned(),
            );
            let wrapped: Vec<Line<'static>> = text
                .split('\n')
                .flat_map(|line| wrap::wrap(&[Span::raw(line.to_owned())], inner, &[], &[]))
                .collect();
            for (index, line) in wrapped.iter().take(3).enumerate() {
                let mut spans = vec![Span::styled(
                    if index == 0 { "    ↳ " } else { "      " },
                    style,
                )];
                spans.extend(
                    line.spans
                        .iter()
                        .map(|s| Span::styled(s.content.clone(), style)),
                );
                lines.push(Line::from(spans));
            }
            if wrapped.len() > 3 {
                lines.push(Line::from(Span::styled("      …", style)));
            }
        }
    }

    fn help_lines(&self) -> Vec<Line<'static>> {
        let mut lines = vec![Line::default()];
        for (key, text) in SHORTCUTS {
            let key = if key.is_empty() { self.queue_hint } else { key };
            let line = vec![
                Span::raw(format!("  {key:<15}")),
                Span::styled(text, self.theme.dim),
            ];
            lines.extend(wrap::wrap(
                &line,
                self.width,
                &[],
                &[Span::raw(" ".repeat(17))],
            ));
        }
        lines
    }

    /// The full-screen transcript while the pager is open.
    pub fn animating(&self) -> bool {
        self.running()
            || (self.side_visible && self.side.as_ref().is_some_and(|side| side.view.busy))
    }

    pub(crate) fn needs_ui_tick(&self) -> bool {
        self.animating()
            || self.escape_pending()
            || self.reflow_pending()
            || self.copy_hint_pending()
    }
    pub fn page_cursor(&self) -> Option<(usize, usize)> {
        self.side
            .as_ref()
            .filter(|_| self.side_visible)
            .and_then(|side| side.cursor)
    }
    pub fn pager_frame(&mut self, rows: usize) -> Option<Vec<Line<'static>>> {
        self.sync_selection_surface();
        let doc_pager = self.active_doc_source() == Some(crate::selection::DocSource::Pager);
        let page = self.page_inner(rows);
        page.map(|mut page| {
            if !doc_pager {
                page = self.selection.frame(page);
            }
            self.paint_copy_hint(&mut page);
            page
        })
    }

    fn render_agents_page(&mut self, rows: usize) -> Option<Vec<Line<'static>>> {
        if !self.agents_visible {
            return None;
        }
        let mut panel = self.agents.take()?;
        let width = crate::subagents::Panel::main_width(self.width);
        self.cache_expanded(width);
        let committed = self.expanded.2.len();
        self.expanded.2.extend(self.transcript.expanded_live(width));
        let page = panel.render(
            self.width,
            rows,
            &self.theme,
            &self.expanded.2,
            self.waiting_prompt_behind(key_dispatch::PanelSlot::Agents),
        );
        self.expanded.2.truncate(committed);
        self.agents = Some(panel);
        Some(page)
    }

    fn side_main_status(&self) -> &'static str {
        if matches!(&self.prompt, Some((_, _, Prompt::Permission(_)))) {
            "needs approval"
        } else if self.prompt.is_some() {
            "needs input"
        } else if self.running() {
            ""
        } else {
            match self.session.last {
                Some(TurnStatus::Completed) => "done",
                Some(TurnStatus::Interrupted) => "interrupted",
                Some(TurnStatus::Failed) => "failed",
                _ => "",
            }
        }
    }

    fn render_side_page(&mut self, rows: usize) -> Option<Vec<Line<'static>>> {
        if !self.side_visible {
            return None;
        }
        let mut side = self.side.take()?;
        let main_status = self.side_main_status();
        side.focused = self.focused;
        let lines = side.render(
            self.width,
            rows,
            &self.theme,
            &self.snapshot(),
            &self.status_line,
            main_status,
        );
        self.side = Some(side);
        Some(lines)
    }

    fn render_pager_page(&mut self, rows: usize) -> Option<Vec<Line<'static>>> {
        self.pager.as_ref()?;
        let width = self.width;
        let theme = self.theme.clone();
        if let Some(held) = self.selection.doc_lines(crate::selection::DocSource::Pager) {
            let selection = &self.selection;
            return self.pager.as_mut().map(|pager| {
                pager.render_with(held, width, rows, &theme, |body, offset| {
                    selection.highlight_slice(body, offset)
                })
            });
        }
        self.cache_expanded(width);
        let committed = self.expanded.2.len();
        self.expanded.2.extend(self.transcript.expanded_live(width));
        let page = self
            .pager
            .as_mut()
            .map(|pager| pager.render(&self.expanded.2, width, rows, &theme));
        self.expanded.2.truncate(committed);
        page
    }

    fn page_inner(&mut self, rows: usize) -> Option<Vec<Line<'static>>> {
        if self.shells_visible
            && let Some(panel) = &mut self.shells
        {
            return Some(panel.render(self.width, rows, &self.theme));
        }
        if let Some(page) = self.render_agents_page(rows) {
            return Some(page);
        }
        if let Some(page) = self.render_side_page(rows) {
            return Some(page);
        }
        let context_needs_input = self.waiting_prompt_behind(key_dispatch::PanelSlot::Context);
        if let Some(panel) = &mut self.context_panel {
            panel.needs_input(context_needs_input);
            return Some(panel.render(self.width, rows, &self.theme));
        }
        if let Some(resume) = &mut self.resume {
            return Some(resume.render(self.width, rows, &self.theme));
        }
        self.render_pager_page(rows)
    }

    fn cache_expanded(&mut self, width: usize) {
        let count = self.transcript.cell_count();
        if self.expanded.1 != width || self.expanded.0 > count {
            self.expanded = (0, width, Vec::new());
        }
        self.expanded
            .2
            .extend(self.transcript.expanded(self.expanded.0, width));
        self.expanded.0 = count;
    }

    fn phase(&self) -> Phase {
        if self.running() {
            if self.prompt.is_some() || self.retry_waiting {
                Phase::Waiting
            } else if self.compaction.is_some() {
                Phase::Compacting
            } else if self.transcript.tools_running() {
                Phase::Working
            } else {
                Phase::Thinking
            }
        } else {
            match self.session.last {
                Some(TurnStatus::Failed) => Phase::Error,
                Some(TurnStatus::Interrupted) => Phase::Cancelled,
                _ => Phase::Ready,
            }
        }
    }

    fn snapshot(&self) -> Snapshot<'_> {
        Snapshot {
            cwd: &self.cwd,
            home: self.home.as_deref(),
            hostname: self.hostname.as_deref(),
            model: self.session.model.as_ref(),
            thinking: self.session.thinking.unwrap_or(ThinkingLevel::Off),
            context: self.session.context.as_ref(),
            total: &self.session.total,
            compacted: self.session.compacted,
            phase: self.phase(),
            permission: self.permission,
            thread: self.thread.as_ref().map(|(id, _)| id.0.as_str()),
            git: &self.git,
        }
    }

    /// `Working (5s • esc to interrupt)`, the current thinking heading, or an active compaction
    /// timed from its start; the label gives way first on narrow terminals so the hint stays.
    fn working(&self, active: Duration, phase: Duration, now: Instant) -> Line<'static> {
        let compaction = self.compaction.as_ref().filter(|_| !self.retry_waiting);
        let label = if self.retry_waiting {
            "Retrying request".to_owned()
        } else if let Some((reason, _, step)) = compaction {
            let label = match reason {
                tiechui_protocol::CompactionReason::Manual => "Compacting context",
                tiechui_protocol::CompactionReason::Threshold => "Auto-compacting",
                tiechui_protocol::CompactionReason::Overflow => "Context overflow, compacting",
            };
            if step.is_empty() {
                label.to_owned()
            } else {
                format!("{label} · {step}")
            }
        } else if self.transcript.tools_running() {
            "Working".to_owned()
        } else {
            self.transcript.status().unwrap_or("Working").to_owned()
        };
        let (active, cancel) = match compaction {
            Some((_, started, _)) => (now.saturating_duration_since(*started), "cancel"),
            None => (active, "interrupt"),
        };
        let bullet = activity::bullet(&self.theme, phase, active);
        let suffix = format!(" ({} • esc to {cancel})", elapsed(active));
        let room = self.width.saturating_sub(2 + wrap::width(&suffix));
        let label = wrap::fit(vec![Span::raw(label)], room.max(1), true);
        let label: String = label.spans.iter().map(|s| s.content.as_ref()).collect();
        let mut spans = vec![bullet, Span::raw(" ")];
        spans.extend(activity::shimmer(&label, &self.theme, phase));
        spans.push(Span::styled(suffix, self.theme.dim));
        wrap::fit(spans, self.width, false)
    }

    /// Streaming tail, live tools, working status, queued previews, then the composer between
    /// two rules, with notices and the mention popup or shortcuts below.
    pub fn live(&mut self) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        self.live_at(Instant::now())
    }

    pub fn live_at(&mut self, now: Instant) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        self.composer_rect = None;
        let lines = self.transcript.live(now - self.epoch, now);
        let (lines, cursor, _) = self.bottom(lines, now);
        (lines, cursor)
    }

    pub fn fullscreen(&self) -> bool {
        self.fullscreen
    }

    fn main_body(&mut self, available: usize, now: Instant) -> Vec<Line<'static>> {
        let vp = Self::main_viewport_for(available, self.height, self.main_view.following());
        let mut body =
            if let Some(held) = self.selection.doc_lines(crate::selection::DocSource::Main) {
                let mut slice = if vp.height == 0 {
                    Vec::new()
                } else {
                    self.main_view.viewport(held, vp.height)
                };
                let offset = self.main_view.offset();
                slice.resize(vp.height, Line::default());
                self.selection.highlight_slice(slice, offset)
            } else {
                let tail = self.transcript.retained_live(now - self.epoch, now);
                let mut slice = if vp.height == 0 {
                    Vec::new()
                } else {
                    self.main_view
                        .viewport_parts(self.transcript.retained(), &tail, vp.height)
                };
                slice.resize(vp.height, Line::default());
                if let Some((row, column)) = self.pointer
                    && self.control_at(row, column).is_some()
                    && let Some(line) = slice.get_mut(row)
                {
                    *line = crate::cells::hovered(line, &self.theme);
                }
                slice
            };
        self.append_follow_row(&mut body, available);
        body
    }

    fn append_follow_row(&mut self, body: &mut Vec<Line<'static>>, available: usize) {
        self.sync_follow_state();
        if self.main_view.following() || available == 0 {
            return;
        }
        let row = if self.follow_pill_visible() {
            self.follow.render(available - 1, self.width, &self.theme)
        } else {
            Line::default()
        };
        body.push(row);
    }

    /// The transcript scrolls independently of the bottom input and interaction area.
    pub fn main_frame(&mut self) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        self.sync_selection_surface();
        self.transcript.discard_history();
        let now = Instant::now();
        let (bottom, cursor, composer_layout) = self.bottom(Vec::new(), now);
        let modal_bottom = self.has_bottom_modal();
        let limit = if modal_bottom {
            self.height
        } else {
            (self.height * 2 / 3).max(8).min(self.height)
        };
        let skip = bottom.len().saturating_sub(limit);
        let bottom = &bottom[skip..];
        let available = self.height.saturating_sub(bottom.len());
        self.main_body_height = available;
        self.composer_rect = composer_layout.and_then(|layout| {
            let vis_start = layout.top.max(skip);
            let vis_end = (layout.top + layout.len).max(skip);
            (vis_start < vis_end).then(|| ComposerRect {
                rows: (available + vis_start - skip)..(available + vis_end - skip),
                first_visible: vis_start - layout.top,
                indent: layout.indent,
                content_width: layout.content_width,
                shell_stripped_first_row: layout.shell_stripped_first_row
                    && vis_start == layout.top,
            })
        });
        let mut frame = self.main_body(available, now);
        frame.truncate(available);
        frame.resize(available, Line::default());
        frame.extend_from_slice(bottom);
        self.paint_copy_hint(&mut frame);
        let cursor = cursor
            .filter(|(row, _)| *row >= skip && !self.selection.active())
            .map(|(row, column)| (available + row - skip, column));
        (frame, cursor)
    }

    fn has_activity_row(&self) -> bool {
        self.goal_status.is_some()
            || self.loop_status.is_some()
            || self.shell_indicator.is_some()
            || self.agent_indicator.is_some()
    }

    fn join_activity(items: &[Vec<Span<'static>>]) -> Vec<Span<'static>> {
        let mut spans = vec![Span::raw("  ")];
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw("   "));
            }
            spans.extend(item.iter().cloned());
        }
        spans
    }

    /// Background shells and agents, the goal and scheduled tasks on one row under the
    /// status line, absent while none runs; the shell and agent counts always lead and
    /// survive narrow screens.
    fn activity(&self) -> Option<Line<'static>> {
        let mut items: Vec<Vec<Span<'static>>> = Vec::new();
        for (indicator, cmd) in [
            (&self.shell_indicator, " · /shells"),
            (&self.agent_indicator, " · /subagents"),
        ] {
            if let Some(count) = indicator {
                items.push(vec![
                    Span::styled(count.clone(), self.theme.accent2),
                    Span::styled(cmd, self.theme.dim),
                ]);
            }
        }
        let indicators = items.len();
        if let Some(text) = &self.goal_status {
            items.push(vec![Span::styled(format!("◈ {text}"), self.theme.accent2)]);
        }
        if let Some(text) = &self.loop_status {
            items.push(vec![Span::styled(text.clone(), self.theme.dim)]);
        }
        let width = self.width.saturating_sub(2);
        let mut spans = Self::join_activity(&items);
        for index in (0..indicators).rev() {
            if wrap::line_width(&Line::from(spans.clone())) <= width {
                break;
            }
            items[index].pop();
            spans = Self::join_activity(&items);
        }
        (!items.is_empty()).then(|| wrap::fit(spans, width, true))
    }

    fn push_bottom_preface(&self, lines: &mut Vec<Line<'static>>, now: Instant) {
        if let Some(side) = &self.side {
            lines.push(Line::from(Span::styled(
                if side.view.busy {
                    "  Side working · ctrl+/ for side"
                } else {
                    "  ctrl+/ for side"
                },
                self.theme.dim,
            )));
        }
        // A prompt replaces the working status and the composer.
        if let Some(started) = self
            .started
            .filter(|_| !self.transcript.answering() && self.prompt.is_none())
        {
            lines.push(Line::default());
            lines.push(
                self.working(
                    self.paused
                        .unwrap_or(now)
                        .saturating_duration_since(started),
                    now - self.epoch,
                    now,
                ),
            );
        }
        self.preview(
            lines,
            "Messages to be submitted after next tool call",
            &self.steering,
            false,
        );
        self.preview(lines, "Queued follow-up inputs", &self.follow_up, true);
        if !self.follow_up.is_empty() {
            let indent = [Span::raw("      ")];
            lines.extend(wrap::wrap(
                &[Span::styled(
                    format!("{} edit last queued message", self.queue_hint),
                    self.theme.dim,
                )],
                self.width,
                &indent,
                &indent,
            ));
        }
        self.push_queue_pause(lines);
        lines.push(Line::default());
    }

    fn push_queue_pause(&self, lines: &mut Vec<Line<'static>>) {
        let Some(reason) = self.queue_pause else {
            return;
        };
        let (label, style) = match reason {
            QueuePauseReason::TurnFailed => {
                ("queue paused after a failed turn", self.theme.warning)
            }
            QueuePauseReason::User => ("queue paused", self.theme.dim),
        };
        let has_preview = !self.steering.is_empty() || !self.follow_up.is_empty();
        if !has_preview {
            lines.push(Line::default());
        }
        let indent = if has_preview {
            [Span::raw("      ")]
        } else {
            [Span::raw("  ")]
        };
        lines.extend(wrap::wrap(
            &[
                Span::styled(label, style),
                Span::styled(" · /queue resume", self.theme.dim),
            ],
            self.width,
            &indent,
            &indent,
        ));
    }

    fn render_bottom_modal(
        &mut self,
        lines: &mut Vec<Line<'static>>,
    ) -> Option<Option<(usize, usize)>> {
        if let Some(picker) = &self.theme_picker {
            lines.extend(picker.render(
                self.width,
                self.height.saturating_sub(lines.len() + 1),
                &self.theme,
            ));
            lines.push(status::line(
                &self.status_line,
                &self.snapshot(),
                self.width,
                &self.theme,
            ));
            return Some(None);
        }
        if let Some((_, _, prompt)) = &mut self.prompt {
            let top = lines.len();
            let (rows, cursor) = prompt.render(self.width, self.height, &self.theme);
            lines.extend(rows);
            return Some(cursor.map(|(row, column)| (top + row, column)));
        }
        if let Some(select) = &self.select {
            let top = lines.len();
            let (rows, cursor) = select.render(self.width, self.height, &self.theme);
            lines.extend(rows);
            return Some(cursor.map(|(row, column)| (top + row, column)));
        }
        if let Some(mut picker) = self.picker.take() {
            let top = lines.len();
            // The screen keeps the bottom rows: the picker may push the gap above it out.
            let (rows, (row, column)) =
                picker.render(&self.snapshot(), self.width, self.height, &self.theme);
            lines.extend(rows);
            self.picker = Some(picker);
            return Some(Some((top + row, column)));
        }
        None
    }

    fn render_composer_block(&mut self) -> (composer::Rendered, ComposerLayout) {
        let shell = self.composer.text().trim_start().starts_with('!');
        let marker = if shell {
            Span::styled("! ", self.theme.error.add_modifier(Modifier::BOLD))
        } else {
            Span::styled(MARKER, Style::default().add_modifier(Modifier::BOLD))
        };
        let indent = wrap::width(MARKER);
        let content_width = self.width.saturating_sub(indent).max(1);
        let rows = self.composer_rows();
        let mut rendered = self
            .composer
            .render(self.width, rows, marker, self.theme.accent);
        let mut shell_stripped_first_row = false;
        // A leading `!` becomes the marker itself.
        if shell
            && rendered.above == 0
            && let Some(text) = rendered.lines.first_mut().and_then(|l| l.spans.get_mut(1))
            && let Some(rest) = text.content.strip_prefix('!')
        {
            text.content = rest.to_owned().into();
            shell_stripped_first_row = true;
            if rendered.cursor.0 == 0 {
                rendered.cursor.1 = rendered.cursor.1.saturating_sub(1);
                if rendered.cursor.1 < indent {
                    rendered.cursor.1 = 0;
                }
            }
        }
        let layout = ComposerLayout {
            top: 0,
            len: rendered.lines.len(),
            indent,
            content_width,
            shell_stripped_first_row,
        };
        (rendered, layout)
    }

    fn push_bottom_footer(&self, lines: &mut Vec<Line<'static>>, now: Instant) {
        if self.composer.escape_pending() {
            let hint = if self.composer.is_empty() {
                "esc again to rewind"
            } else {
                "esc again to clear input"
            };
            lines.push(Line::from(Span::styled(
                format!("  {hint}"),
                self.theme.dim,
            )));
        }
        if let Some(notice) = &self.notice {
            lines.push(Line::from(Span::styled(
                format!("  {notice}"),
                self.theme.dim,
            )));
        }
        if let Some((attempt, maximum, deadline)) = self.retry_countdown {
            let seconds = deadline
                .saturating_duration_since(now)
                .as_millis()
                .div_ceil(1000);
            let maximum = maximum.map_or_else(|| "?".into(), |n| n.to_string());
            lines.extend(wrap::wrap(
                &[Span::styled(
                    format!("Retry {attempt}/{maximum} in {seconds}s · Esc cancel · /retry now"),
                    self.theme.dim,
                )],
                self.width,
                &[Span::raw("  ")],
                &[Span::raw("  ")],
            ));
        }
        if self.help && self.popup_hints().is_none() {
            lines.extend(self.help_lines());
        }
        // An open menu takes the status line's row for its keys.
        lines.push(match self.popup_hints() {
            Some(pairs) => sheet::hints(&self.theme, pairs, None, self.width),
            None => status::line(&self.status_line, &self.snapshot(), self.width, &self.theme),
        });
        lines.extend(self.activity());
        if self.stash.is_some() {
            lines.push(wrap::fit(
                vec![Span::styled(
                    "  Draft stashed · alt+s restore / swap · restores after submit",
                    self.theme.dim,
                )],
                self.width,
                true,
            ));
        }
    }

    fn bottom(
        &mut self,
        mut lines: Vec<Line<'static>>,
        now: Instant,
    ) -> (
        Vec<Line<'static>>,
        Option<(usize, usize)>,
        Option<ComposerLayout>,
    ) {
        self.push_bottom_preface(&mut lines, now);
        if let Some(cursor) = self.render_bottom_modal(&mut lines) {
            return (lines, cursor, None);
        }
        let (rendered, mut layout) = self.render_composer_block();
        let budget = (self.height * 2 / 3).max(8).min(self.height);
        let footer = 3
            + usize::from(self.has_activity_row())
            + usize::from(self.stash.is_some())
            + usize::from(self.notice.is_some())
            + usize::from(self.retry_countdown.is_some())
            + usize::from(self.composer.escape_pending());
        let menu_height = budget.saturating_sub(layout.len + footer);
        lines.extend(self.render_popup(menu_height));
        lines.push(self.rule(rendered.above, "↑"));
        layout.top = lines.len();
        lines.extend(rendered.lines);
        lines.push(self.rule(rendered.below, "↓"));
        self.push_bottom_footer(&mut lines, now);
        let (row, column) = rendered.cursor;
        (lines, Some((layout.top + row, column)), Some(layout))
    }

    fn popup_hints(&self) -> Option<&'static [(&'static str, &'static str)]> {
        if self.menu.is_some() || self.arg_menu.is_some() {
            Some(&[("tab", "complete"), ("enter", "run"), ("esc", "close")])
        } else if let Some(mention) = &self.mention {
            if mention.skills {
                Some(&[("tab/enter", "insert"), ("esc", "close")])
            } else {
                Some(&[
                    ("tab", "open/complete"),
                    ("enter", "insert"),
                    ("shift+tab", "filter"),
                    ("esc", "close"),
                ])
            }
        } else {
            None
        }
    }

    fn render_popup(&self, menu_height: usize) -> Vec<Line<'static>> {
        if let Some(menu) = &self.menu {
            return commands::popup(
                &self.commands,
                &menu.matches,
                menu.selected,
                self.composer
                    .text()
                    .trim_start()
                    .strip_prefix('/')
                    .unwrap_or_default(),
                self.session.model.as_ref(),
                self.width,
                menu_height,
                &self.theme,
            );
        }
        if let Some(arg_menu) = &self.arg_menu {
            return commands::argument_popup(
                &arg_menu.completion,
                arg_menu.selected,
                self.width,
                menu_height,
                &self.theme,
            );
        }
        if let Some(mention) = &self.mention {
            return self.render_mention_popup(mention, menu_height);
        }
        Vec::new()
    }

    fn mention_popup_status(&self, mention: &Mention, files: bool) -> String {
        let loading = files
            && ((self.index_state != IndexState::Idle && self.index.is_none())
                || self.index.as_ref().is_some_and(Index::pending));
        let warning = self
            .index
            .as_ref()
            .filter(|_| files)
            .and_then(|index| index.warning.as_deref());
        if let Some(warning) = warning {
            warning.into()
        } else if loading {
            format!(
                "Scanning… {} paths",
                self.index.as_ref().map_or(0, Index::discovered)
            )
        } else if mention.matches.is_empty() {
            if mention.skills {
                "No matching skills"
            } else {
                "No matches"
            }
            .into()
        } else if mention.skills {
            mention
                .matches
                .get(mention.selected)
                .and_then(|m| m.resource.as_ref())
                .map_or(String::new(), |r| {
                    format!("{} · {}", r.description, r.path.as_deref().unwrap_or(""))
                })
        } else {
            let resources = mention
                .matches
                .iter()
                .filter(|m| m.resource.is_some())
                .count();
            format!(
                "{} matches",
                resources
                    + self
                        .index
                        .as_ref()
                        .filter(|_| files)
                        .map_or(0, Index::match_count)
            )
        }
    }

    fn render_mention_popup(&self, mention: &Mention, menu_height: usize) -> Vec<Line<'static>> {
        let files = !mention.skills && self.resource_picker.is_none();
        let status = self.mention_popup_status(mention, files);
        mentions::popup(
            &mention.matches,
            mention.selected,
            mention.skills,
            self.search_mode,
            &status,
            self.width,
            menu_height,
            &self.theme,
        )
    }
}

#[cfg(test)]
mod command_gating_tests {
    use super::key_dispatch::tests::test_app as sample_app;
    use super::*;
    use tiechui_protocol::{CommandInfo, CommandKind};

    fn set_model(app: &mut App, levels: Vec<ThinkingLevel>) {
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::SessionUpdated {
                model: ModelInfo {
                    provider: "fixture".into(),
                    id: "m".into(),
                    context_window: 100_000,
                    reasoning: levels.len() > 1,
                    runtime_options: None,
                    thinking_levels: levels,
                },
                thinking: Some(ThinkingLevel::Off),
                runtime_options: None,
                context: None,
                total: TokenUsage::default(),
            },
        });
    }

    fn live_text(app: &mut App) -> String {
        app.live()
            .0
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.into_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn type_text(app: &mut App, text: &str) {
        let mut at = Instant::now();
        for ch in text.chars() {
            at += Duration::from_millis(50);
            app.key_at(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), at);
        }
    }

    #[test]
    fn commands_popup_hides_thinking_until_model_reports_levels() {
        let mut app = sample_app();
        type_text(&mut app, "/think");
        assert!(live_text(&mut app).contains("No matching commands"));

        set_model(&mut app, vec![]);
        assert!(live_text(&mut app).contains("No matching commands"));

        set_model(&mut app, vec![ThinkingLevel::Off]);
        assert!(live_text(&mut app).contains("No matching commands"));

        set_model(&mut app, vec![ThinkingLevel::Off, ThinkingLevel::High]);
        assert!(live_text(&mut app).contains("/thinking"));

        set_model(&mut app, vec![ThinkingLevel::Off]);
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        type_text(&mut app, "/thinking");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(live_text(&mut app).contains("does not support thinking levels"));
        assert!(app.select.is_none());

        type_text(&mut app, "/thinking off");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.take_thinking_save().as_deref(), Some("off"));
    }

    #[test]
    fn commands_popup_hides_retry_unless_retry_is_available() {
        let mut app = sample_app();
        type_text(&mut app, "/ret");
        assert!(live_text(&mut app).contains("No matching commands"));

        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::RetryAvailable { available: true },
        });
        assert!(live_text(&mut app).contains("/retry"));

        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::RetryAvailable { available: false },
        });
        assert!(live_text(&mut app).contains("No matching commands"));
    }

    #[test]
    fn commands_popup_shows_skill_tag_for_external_skill() {
        let mut app = sample_app();
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::CommandsUpdated {
                commands: vec![CommandInfo {
                    name: "review".into(),
                    description: "Review changes".into(),
                    argument_hint: None,
                    kind: CommandKind::Skill,
                }],
            },
        });
        type_text(&mut app, "/rev");
        let rendered = live_text(&mut app);
        let row = rendered
            .lines()
            .find(|line| line.contains("/review"))
            .expect("review row");
        assert!(row.contains("skill"), "{row}");
        assert!(!row.contains("module"), "{row}");
    }

    #[test]
    fn permissions_yolo_confirmation_delays_config_save_until_confirmed() {
        let mut app = sample_app();
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::CommandsUpdated {
                commands: vec![CommandInfo {
                    name: "permissions".into(),
                    description: "Switch mode".into(),
                    argument_hint: None,
                    kind: CommandKind::Command,
                }],
            },
        });
        type_text(&mut app, "/permissions");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        assert!(app.take_submissions().is_empty());
        assert!(app.take_permission_mode_save().is_none());
        assert!(live_text(&mut app).contains("Enable yolo mode?"));

        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.take_submissions().is_empty());
        assert!(app.take_permission_mode_save().is_none());

        type_text(&mut app, "/permissions");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
        let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
        assert_eq!(
            ops,
            vec![Op::RunCommand {
                name: "permissions".into(),
                arguments: "yolo".into(),
            }]
        );
        assert_eq!(app.take_permission_mode_save().as_deref(), Some("yolo"));
    }

    fn assert_double_esc_undo(app: &mut App, text: &str) {
        app.composer.clear();
        app.paste(text);
        let now = Instant::now();
        app.key_at(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), now);
        app.key_at(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            now + Duration::from_millis(50),
        );
        assert!(app.composer.is_empty());
        app.key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::CONTROL));
        assert_eq!(app.composer.text(), text);
    }

    #[test]
    fn composer_discard_can_be_undone_after_ctrl_c_shell_esc_and_double_esc() {
        let mut app = sample_app();
        app.paste("keep this draft");
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.composer.is_empty());
        app.key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::CONTROL));
        assert_eq!(app.composer.text(), "keep this draft");

        app.composer.clear();
        app.paste("!echo hello");
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.composer.is_empty());
        app.key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::CONTROL));
        assert_eq!(app.composer.text(), "!echo hello");

        assert_double_esc_undo(&mut app, "double esc plain");

        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::CommandsUpdated {
                commands: vec![CommandInfo {
                    name: "rewind".into(),
                    description: "Rewind".into(),
                    argument_hint: None,
                    kind: CommandKind::Command,
                }],
            },
        });
        assert_double_esc_undo(&mut app, "double esc rewind");
    }
}
