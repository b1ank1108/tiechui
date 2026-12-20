//! Interactive terminal client for a Tiechui session, driven only by protocol events.

pub mod activity;
mod app;
mod ask;
pub mod btw;
pub mod capabilities;
pub mod cells;
pub mod command_usage;
pub mod commands;
mod completion;
pub mod composer;
pub mod consent;
pub mod context;
pub mod copy;
pub mod diff;
mod editor;
mod elicitation;
mod goal;
pub mod header;
mod history;
pub mod information;
pub mod markdown;
pub mod mentions;
pub mod pager;
pub mod palette;
mod paste;
pub mod paste_burst;
pub use paste::Clipboard;
mod permission;
mod program;
mod prompt;
pub mod render;
pub mod resume;
pub mod rewind;
mod select;
pub mod selection;
mod sheet;
pub mod shells;
pub mod status;
mod status_picker;
mod stream;
pub mod subagents;
pub mod syntax;
pub mod terminal;
pub mod theme;
pub mod theme_picker;
pub mod tools;
mod transcript;
pub mod wrap;

#[cfg(test)]
#[cfg(windows)]
mod windows_tests;

use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event as TermEvent, EventStream,
    KeyboardEnhancementFlags, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, size};
use futures::future::LocalBoxFuture;
use futures::{Stream, StreamExt};
use tiechui_protocol::{Event, Op, SessionEpoch, Submission};
use tokio::sync::{broadcast, mpsc};

pub use activity::elapsed;
pub use app::{App, Exit, queue_hint};

use crate::capabilities::{TerminalCapabilities, TerminalName};
use crate::palette::Palette;
use crate::render::Screen;
use crate::theme::Theme;

pub struct Client {
    pub submissions: mpsc::Sender<Box<Submission>>,
    pub events: broadcast::Receiver<Event>,
}

/// The session `/new`, `/resume` or `/reload` asks the host for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    New,
    Resume(PathBuf),
    /// The current session again, with its configuration and resources read anew.
    Reload,
}

pub struct Opened {
    pub client: Client,
    pub cwd: PathBuf,
    pub status_line: status::StatusLineConfig,
    pub copy_on_select: bool,
    pub syntax_theme: Option<String>,
    /// What preparing the session reported.
    pub warnings: Vec<String>,
}

/// Ends the current session, then opens the one asked for at the given epoch: above every
/// epoch the client has seen, so nothing from the old session passes for the new one's.
pub type Switch =
    Box<dyn FnMut(Target, SessionEpoch) -> LocalBoxFuture<'static, Result<Opened, String>>>;

pub struct Host {
    pub switch: Switch,
    pub services: Arc<dyn Services>,
}

/// Blocking storage operations owned by the embedding application.
pub trait Services: Send + Sync {
    fn read(
        &self,
        cwd: &Path,
        read: resume::Read,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> resume::Loaded;
    fn save_status_line(&self, line: &status::StatusLineConfig) -> Result<(), String>;
    fn save_theme(&self, name: &str) -> Result<(), String>;
    fn save_model(&self, model: &str) -> Result<(), String>;
    fn save_thinking(&self, level: &str) -> Result<(), String>;
    fn save_permission_mode(&self, mode: &str) -> Result<(), String>;
    fn trust(&self, cwd: &Path, arguments: &str) -> String;
}

#[derive(Debug)]
pub struct Options {
    /// Preserve the terminal's native scrollback instead of owning a fullscreen transcript.
    pub no_alt_screen: bool,
    pub syntax_theme: Option<String>,
    pub themes_dir: Option<PathBuf>,
    /// Sent once the first thread starts, as `chui exec` does: the command line's model and
    /// thinking level, persisted by the session.
    pub startup: Vec<Op>,
    /// Root for `@` mentions and relative pasted image paths.
    pub cwd: PathBuf,
    /// `input-history.jsonl`; `None` keeps history in memory only.
    pub history: Option<PathBuf>,
    /// The retrieval key advertised in the queue preview; `run` detects it from the terminal.
    pub queue_hint: Option<&'static str>,
    /// Shown as `~` in the status line.
    pub home: Option<PathBuf>,
    /// The hostname item's value; `run` reads the machine's when unset.
    pub hostname: Option<String>,
    pub status_line: status::StatusLineConfig,
    pub copy_on_select: bool,
    /// Starts with the resume picker instead of a session; leaving it starts a new one.
    pub pick: bool,
    /// Prints the session header when a session opens, as the interactive UI does.
    pub banner: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            no_alt_screen: false,
            syntax_theme: None,
            themes_dir: None,
            startup: Vec::new(),
            cwd: PathBuf::new(),
            history: None,
            queue_hint: None,
            home: None,
            hostname: None,
            status_line: status::StatusLineConfig::default(),
            copy_on_select: true,
            pick: false,
            banner: false,
        }
    }
}

static ENHANCED: AtomicBool = AtomicBool::new(false);
static ALT_ENHANCED: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCED_SUPPORTED: AtomicBool = AtomicBool::new(false);
static ALTERNATE: AtomicBool = AtomicBool::new(false);
static MOUSE: terminal::MouseCapture = terminal::MouseCapture::new();
static ALTERNATE_SCROLL: terminal::AlternateScroll = terminal::AlternateScroll::new();
static CURSOR_SHAPE: terminal::CursorShape = terminal::CursorShape::new();

#[derive(Clone, Copy)]
enum SetupProbe {
    Probe,
    Skip,
    Reuse,
}

fn alternate(out: &mut impl Write, enter: bool) -> io::Result<()> {
    if ALTERNATE.swap(enter, Ordering::SeqCst) != enter {
        if !enter && ALT_ENHANCED.swap(false, Ordering::SeqCst) {
            execute!(out, PopKeyboardEnhancementFlags)?;
        }
        write!(out, "{}", if enter { "\x1b[?1049h" } else { "\x1b[?1049l" })?;
        // The alternate buffer has an independent keyboard-mode stack.
        if enter && ENHANCED.load(Ordering::SeqCst) {
            enhance(out)?;
            ALT_ENHANCED.store(true, Ordering::SeqCst);
        }
    }
    Ok(())
}

fn restore() {
    let mut out = io::stdout();
    let mouse_was_active = MOUSE.is_active();
    let _ = MOUSE.disable(&mut out);
    let _ = ALTERNATE_SCROLL.restore(&mut out);
    let _ = alternate(&mut out, false);
    if ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        DisableBracketedPaste,
        crossterm::event::DisableFocusChange
    );
    let _ = CURSOR_SHAPE.restore(&mut out);
    let _ = write!(out, "\x1b[?2026l\x1b[0m\x1b[?25h");
    let _ = out.flush();
    #[cfg(unix)]
    if mouse_was_active && io::stdin().is_terminal() {
        terminal::drain_exit_reports(&mut out);
        discard_os_stdin_typeahead();
    }
    #[cfg(not(unix))]
    let _ = mouse_was_active;
    let _ = disable_raw_mode();
}

fn apply_startup_probe(out: &mut impl Write, mode: SetupProbe) {
    match mode {
        SetupProbe::Probe => {
            let probe = terminal::probe_startup(out);
            ALTERNATE_SCROLL.set_initial(probe.alternate_scroll);
            KEYBOARD_ENHANCED_SUPPORTED.store(probe.keyboard_enhancement, Ordering::SeqCst);
        }
        SetupProbe::Skip => {
            ALTERNATE_SCROLL.set_initial(None);
            KEYBOARD_ENHANCED_SUPPORTED.store(false, Ordering::SeqCst);
        }
        SetupProbe::Reuse => {}
    }
}

fn setup(out: &mut impl Write, fullscreen: bool, mode: SetupProbe) -> io::Result<()> {
    enable_raw_mode()?;
    apply_startup_probe(out, mode);
    if fullscreen {
        alternate(out, true)?;
    }
    execute!(
        out,
        EnableBracketedPaste,
        crossterm::event::EnableFocusChange
    )?;
    // Disambiguated keys make Shift+Enter, Alt combinations and a lone Esc reliable.
    if KEYBOARD_ENHANCED_SUPPORTED.load(Ordering::SeqCst) {
        enhance(out)?;
        let flag = if fullscreen { &ALT_ENHANCED } else { &ENHANCED };
        flag.store(true, Ordering::SeqCst);
    }
    Ok(())
}

fn sync_mouse(out: &mut impl Write, active: &mut bool, want: bool) -> io::Result<()> {
    if *active == want {
        return Ok(());
    }
    *active = want;
    if want {
        ALTERNATE_SCROLL.disable(out)?;
        MOUSE.enable(out)
    } else {
        MOUSE.disable(out)?;
        ALTERNATE_SCROLL.restore(out)
    }
}

fn enhance(out: &mut impl Write) -> io::Result<()> {
    execute!(
        out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
}

/// Runs until the user quits or the session ends. The terminal is restored on every exit path.
/// `client` is `None` when the resume picker comes first.
pub async fn run(client: Option<Client>, host: Host, options: Options) -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "the interactive UI needs a terminal; use chui exec",
        ));
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        previous(info);
    }));
    let capabilities = TerminalCapabilities::detect();
    let probe = if capabilities.terminal() == TerminalName::Dumb {
        SetupProbe::Skip
    } else {
        SetupProbe::Probe
    };
    let mut out = io::stdout();
    let result = match setup(&mut out, !options.no_alt_screen, probe) {
        Ok(()) => session(client, host, options, capabilities, &mut out).await,
        Err(error) => Err(error),
    };
    restore();
    result
}

async fn next_event(client: &mut Option<Client>) -> Result<Event, broadcast::error::RecvError> {
    match client {
        Some(client) => client.events.recv().await,
        None => std::future::pending().await,
    }
}

async fn session(
    mut client: Option<Client>,
    mut host: Host,
    mut options: Options,
    capabilities: TerminalCapabilities,
    out: &mut io::Stdout,
) -> io::Result<()> {
    let mut replies = terminal::ReplyFilter::default();
    let can_query_colors = cfg!(not(windows)) && capabilities.terminal() != TerminalName::Dumb;
    // On Windows the replies arrive as plain keys that `ReplyFilter` does not recognize.
    #[cfg(not(windows))]
    let mut last_color_query: Option<Instant> = {
        write!(out, "\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[c")?;
        out.flush()?;
        let now = Instant::now();
        replies.expect_reply(now);
        Some(now)
    };
    #[cfg(windows)]
    let mut last_color_query: Option<Instant> = None;
    let theme = Theme::new(Palette {
        level: capabilities.color_level(),
        foreground: None,
        background: None,
    });
    let (columns, rows) = size()?;
    let mut height = usize::from(rows);
    options.queue_hint = options.queue_hint.or(Some(capabilities.queue_hint()));
    options.hostname = options.hostname.or_else(status::hostname);
    let mut app = App::new(theme, usize::from(columns), options);
    app.resize(usize::from(columns), height);
    let mut screen = Screen::default();
    let mut canvas = render::Canvas::default();
    let reflow_cap = capabilities.reflow_cap();
    let osc52_target = capabilities.osc52_target();
    let mut keys = EventBatcher::new(EventStream::new());
    let mut switching: Option<LocalBoxFuture<'static, Result<Opened, String>>> = None;
    // Fast enough for the working shimmer's two-second sweep.
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut search_tick = tokio::time::interval(Duration::from_millis(16));
    search_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut autoscroll_tick = tokio::time::interval(Duration::from_millis(50));
    autoscroll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut paste_burst_tick = tokio::time::interval(Duration::from_millis(4));
    paste_burst_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let clipboard_cancel = tokio_util::sync::CancellationToken::new();
    let _clipboard_guard = clipboard_cancel.clone().drop_guard();
    let (pasted, mut pastes) = mpsc::channel(1);
    let (indexed, mut index) = mpsc::channel(1);
    let (fetched, mut git) = mpsc::channel(1);
    let (failed, mut failures) = mpsc::channel(1);
    let (reported, mut reports) = mpsc::channel::<(&'static str, String)>(1);
    let (read, mut reads) = mpsc::channel(8);
    let mut mouse = false;
    'session: loop {
        flush_typeahead_if_requested(&mut app, &mut keys).await;
        sync_mouse(out, &mut mouse, app.fullscreen() || app.context_open())?;
        if let Some(text) = app.take_copy() {
            let sequence = copy::encode(&text, osc52_target);
            if let Some(sequence) = &sequence {
                out.write_all(sequence.as_bytes())?;
                out.flush()?;
            }
            app.copy_finished(text.chars().count(), sequence.is_some(), Instant::now());
        }
        // Requests first, so the startup picker's listing starts before any key.
        if let Some((cwd, generation, cancel)) = app.take_index_request() {
            let indexed = indexed.clone();
            tokio::spawn(async move {
                let built = mentions::build(cwd, cancel.clone()).await;
                if !cancel.is_cancelled() {
                    let _ = indexed.send((generation, built)).await;
                }
            });
        }
        if let Some((cwd, fields)) = app.take_git_request() {
            let fetched = fetched.clone();
            tokio::spawn(async move {
                let _ = fetched.send((fields, status::git(cwd, fields).await)).await;
            });
        }
        spawn_preference_saves(&mut app, &host.services, &failed);
        // One switch at a time: a later request waits in the app.
        let shown = app.thread().is_some();
        if switching.is_none()
            && let Some((target, epoch)) = app.take_switch()
        {
            // The startup picker leaves the shell's output alone.
            if shown && target != Target::Reload && !app.fullscreen() {
                alternate(out, false)?;
                screen.wipe(out)?;
            }
            client = None;
            switching = Some((host.switch)(target, epoch));
        }
        if let Some(batch) = app.take_reads() {
            for request in batch.reads {
                let (read, cancel) = (read.clone(), batch.cancel.clone());
                let services = host.services.clone();
                let cwd = app.cwd().to_owned();
                let generation = batch.generation;
                tokio::task::spawn_blocking(move || {
                    let loaded = services.read(&cwd, request, &cancel);
                    if !cancel.is_cancelled() {
                        let _ = read.blocking_send((generation, loaded));
                    }
                });
            }
        }
        if let Some(arguments) = app.take_trust() {
            let reported = reported.clone();
            let services = host.services.clone();
            let cwd = app.cwd().to_owned();
            tokio::task::spawn_blocking(move || {
                let text = services.trust(&cwd, &arguments);
                let _ = reported.blocking_send(("trust", text));
            });
        }
        if let Some(client) = &client {
            for submission in app.take_submissions() {
                if client.submissions.send(Box::new(submission)).await.is_err() {
                    if !app.fullscreen() {
                        screen.clear(out)?;
                    }
                    return Ok(());
                }
            }
        }
        if let Some(page) = app.pager_frame(height) {
            alternate(out, true)?;
            canvas.draw(out, &page, app.page_cursor())?;
        } else if app.fullscreen() {
            let (frame, cursor) = app.main_frame();
            canvas.draw(out, &frame, cursor)?;
        } else {
            alternate(out, false)?;
            canvas.invalidate();
            let reflow = app.reflow(Instant::now(), reflow_cap);
            if reflow.is_some() {
                write!(out, "\x1b[?2026h")?;
                screen.wipe(out)?;
            }
            if reflow.is_some() || !app.reflow_pending() {
                let (live, cursor) = app.live();
                let history = reflow.unwrap_or_else(|| app.take_history());
                screen.frame(out, &history, &live, cursor, height)?;
            }
        }
        tokio::select! {
            _ = paste_burst_tick.tick(), if app.has_pending_paste_burst() || replies.has_pending() => {
                let now = Instant::now();
                if app.has_pending_paste_burst() {
                    app.flush_paste_burst(now);
                }
                let flushed = replies.flush_expired(now);
                if !flushed.is_empty() {
                    let mut ui = TermUi {
                        out,
                        screen: &mut screen,
                        canvas: &mut canvas,
                        height: &mut height,
                        mouse: &mut mouse,
                    };
                    if !dispatch_filtered_keys(
                        flushed,
                        &mut app,
                        &pasted,
                        &clipboard_cancel,
                        &mut ui,
                    )? {
                        break 'session;
                    }
                }
            }
            _ = search_tick.tick(), if app.searching() => app.search_step(),
            _ = autoscroll_tick.tick(), if app.autoscrolling() => { app.autoscroll_tick(); },
            input = keys.next() => match input {
                Some(Ok(input)) => {
                    let mut ui = TermUi {
                        out,
                        screen: &mut screen,
                        canvas: &mut canvas,
                        height: &mut height,
                        mouse: &mut mouse,
                    };
                    if !handle_terminal_input(
                        input,
                        TerminalInputContext {
                            app: &mut app,
                            replies: &mut replies,
                            can_query_colors,
                            last_color_query: &mut last_color_query,
                            pasted: &pasted,
                            clipboard_cancel: &clipboard_cancel,
                            ui: &mut ui,
                        },
                    )? {
                        break 'session;
                    }
                }
                Some(Err(error)) => return Err(error),
                None => break,
            },
            event = next_event(&mut client) => match event {
                Ok(event) => app.event(event),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            Some(opened) = async { Some(switching.as_mut()?.await) }, if switching.is_some() => {
                switching = None;
                let opened = opened.map_err(io::Error::other)?;
                client = Some(opened.client);
                app.reload_theme(opened.syntax_theme);
                app.opened(opened.cwd, opened.status_line, opened.copy_on_select, opened.warnings);
            }
            Some((ticket, content)) = pastes.recv() => app.clipboard_received(ticket, content),
            Some((generation, loaded)) = reads.recv() => app.loaded(generation, loaded),
            Some((generation, built)) = index.recv() => app.set_index_result(generation, built),
            Some((fields, facts)) = git.recv() => app.set_git(fields, facts),
            Some(message) = failures.recv() => app.set_notice(message),
            Some((name, text)) = reports.recv() => app.command_output(name, text),
            _ = tick.tick(), if app.animating() || app.escape_pending() || app.reflow_pending() || app.copy_hint_pending() => {
                let now = Instant::now();
                app.expire_escape(now);
                app.expire_copy_hint(now);
            }
        }
    }
    if app.fullscreen() {
        return Ok(());
    }
    alternate(out, false)?;
    let history = app.take_history();
    screen.frame(out, &history, &[], None, height)?;
    screen.clear(out)
}

#[cfg(unix)]
fn suspend() {
    // SAFETY: raising SIGTSTP stops the process until SIGCONT, as a shell's Ctrl-Z would.
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
}

#[cfg(not(unix))]
fn suspend() {}

const MAX_WHEEL_BATCH: usize = 64;
const MAX_TYPEAHEAD_DRAIN: usize = 256;

fn spawn_save<T: Send + 'static>(
    value: Option<T>,
    services: &Arc<dyn Services>,
    failed: &mpsc::Sender<String>,
    label: &'static str,
    save: fn(&dyn Services, &T) -> Result<(), String>,
) {
    let Some(value) = value else {
        return;
    };
    let (services, failed) = (services.clone(), failed.clone());
    tokio::task::spawn_blocking(move || {
        if let Err(error) = save(services.as_ref(), &value) {
            let _ = failed.blocking_send(format!("{label} not saved: {error}"));
        }
    });
}

fn spawn_preference_saves(
    app: &mut App,
    services: &Arc<dyn Services>,
    failed: &mpsc::Sender<String>,
) {
    spawn_save(
        app.take_save(),
        services,
        failed,
        "Status line",
        |svc, line| svc.save_status_line(line),
    );
    spawn_save(
        app.take_theme_save(),
        services,
        failed,
        "Theme",
        |svc, name| svc.save_theme(name),
    );
    spawn_save(
        app.take_model_save(),
        services,
        failed,
        "Model",
        |svc, model| svc.save_model(model),
    );
    spawn_save(
        app.take_thinking_save(),
        services,
        failed,
        "Thinking level",
        |svc, level| svc.save_thinking(level),
    );
    spawn_save(
        app.take_permission_mode_save(),
        services,
        failed,
        "Permission mode",
        |svc, mode| svc.save_permission_mode(mode),
    );
}

#[cfg(unix)]
fn discard_os_stdin_typeahead() {
    if io::stdin().is_terminal() {
        unsafe {
            libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
        }
    }
}

#[cfg(not(unix))]
fn discard_os_stdin_typeahead() {}

async fn flush_typeahead_if_requested<S>(app: &mut App, keys: &mut EventBatcher<S>)
where
    S: Stream<Item = io::Result<TermEvent>> + Unpin,
{
    if app.take_discard_typeahead() {
        discard_os_stdin_typeahead();
        keys.discard_typeahead().await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TerminalInput {
    Event(TermEvent),
    Wheel { event: MouseEvent, count: usize },
}

fn is_wheel(kind: MouseEventKind) -> bool {
    matches!(kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
}

fn same_wheel(a: MouseEvent, b: MouseEvent) -> bool {
    is_wheel(a.kind) && a.kind == b.kind && a.modifiers == b.modifiers
}

fn is_typeahead_item(item: &Option<io::Result<TermEvent>>) -> bool {
    matches!(item, Some(Ok(TermEvent::Key(_) | TermEvent::Paste(_))))
}

struct EventBatcher<S> {
    inner: S,
    pending: VecDeque<Option<io::Result<TermEvent>>>,
}

struct TermUi<'a> {
    out: &'a mut io::Stdout,
    screen: &'a mut Screen,
    canvas: &'a mut render::Canvas,
    height: &'a mut usize,
    mouse: &'a mut bool,
}

fn dispatch_wheel(app: &mut App, event: MouseEvent, count: usize) {
    for _ in 0..count {
        app.mouse(event);
    }
}

fn is_ctrl_v(key: crossterm::event::KeyEvent) -> bool {
    key.code == crossterm::event::KeyCode::Char('v')
        && key.modifiers == crossterm::event::KeyModifiers::CONTROL
        && key.kind != crossterm::event::KeyEventKind::Release
}

fn suspend_session(app: &App, ui: &mut TermUi<'_>) -> io::Result<()> {
    if !app.fullscreen() {
        ui.screen.clear(ui.out)?;
    }
    restore();
    suspend();
    setup(ui.out, app.fullscreen(), SetupProbe::Reuse)?;
    ui.canvas.invalidate();
    *ui.mouse = false;
    Ok(())
}

const FOCUS_COLOR_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

fn dispatch_filtered_keys(
    keys: Vec<crossterm::event::KeyEvent>,
    app: &mut App,
    pasted: &mpsc::Sender<(app::PasteTicket, Option<paste::Clipboard>)>,
    clipboard_cancel: &tokio_util::sync::CancellationToken,
    ui: &mut TermUi<'_>,
) -> io::Result<bool> {
    for key in keys {
        if is_ctrl_v(key) {
            if let Some(ticket) = app.clipboard_ticket() {
                let pasted = pasted.clone();
                let cancel = clipboard_cancel.child_token();
                tokio::spawn(async move {
                    let content = paste::clipboard(cancel).await;
                    let _ = pasted.send((ticket, content)).await;
                });
            }
            continue;
        }
        match app.key(key) {
            Exit::Running => {}
            Exit::Quit => return Ok(false),
            Exit::Suspend => suspend_session(app, ui)?,
        }
        if app.discard_typeahead_pending() {
            break;
        }
    }
    Ok(true)
}

fn handle_key_event(
    key: crossterm::event::KeyEvent,
    app: &mut App,
    replies: &mut terminal::ReplyFilter,
    pasted: &mpsc::Sender<(app::PasteTicket, Option<paste::Clipboard>)>,
    clipboard_cancel: &tokio_util::sync::CancellationToken,
    ui: &mut TermUi<'_>,
) -> io::Result<bool> {
    let (keys, colors) = replies.key(key);
    if let Some((foreground, background)) = colors {
        app.colors(foreground, background);
    }
    dispatch_filtered_keys(keys, app, pasted, clipboard_cancel, ui)
}

struct TerminalInputContext<'a, 'ui> {
    app: &'a mut App,
    replies: &'a mut terminal::ReplyFilter,
    can_query_colors: bool,
    last_color_query: &'a mut Option<Instant>,
    pasted: &'a mpsc::Sender<(app::PasteTicket, Option<paste::Clipboard>)>,
    clipboard_cancel: &'a tokio_util::sync::CancellationToken,
    ui: &'a mut TermUi<'ui>,
}

fn handle_terminal_input(
    input: TerminalInput,
    ctx: TerminalInputContext<'_, '_>,
) -> io::Result<bool> {
    let TerminalInputContext {
        app,
        replies,
        can_query_colors,
        last_color_query,
        pasted,
        clipboard_cancel,
        ui,
    } = ctx;
    match input {
        TerminalInput::Wheel { event, count } => dispatch_wheel(app, event, count),
        TerminalInput::Event(TermEvent::Key(key)) => {
            return handle_key_event(key, app, replies, pasted, clipboard_cancel, ui);
        }
        TerminalInput::Event(TermEvent::FocusLost) => app.focus(false),
        TerminalInput::Event(TermEvent::FocusGained) => {
            app.focus(true);
            let now = Instant::now();
            let due = last_color_query.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= FOCUS_COLOR_REFRESH_INTERVAL
            });
            if can_query_colors && due {
                let _ = write!(ui.out, "\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
                let _ = ui.out.flush();
                replies.expect_reply(now);
                *last_color_query = Some(now);
            }
        }
        TerminalInput::Event(TermEvent::Paste(text)) => app.paste(&text),
        TerminalInput::Event(TermEvent::Mouse(event)) => app.mouse(event),
        TerminalInput::Event(TermEvent::Resize(columns, rows)) => {
            *ui.height = usize::from(rows);
            app.resize(usize::from(columns), *ui.height);
            ui.canvas.invalidate();
        }
    }
    Ok(true)
}

impl<S> EventBatcher<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            pending: VecDeque::new(),
        }
    }
}

impl<S> EventBatcher<S>
where
    S: Stream<Item = io::Result<TermEvent>> + Unpin,
{
    fn take_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Result<TermEvent>>> {
        match self.pending.pop_front() {
            Some(item) => Poll::Ready(item),
            None => Pin::new(&mut self.inner).poll_next(cx),
        }
    }

    fn drain_wheel(&mut self, cx: &mut Context<'_>, mut wheel: MouseEvent) -> (MouseEvent, usize) {
        let mut count = 1;
        while count < MAX_WHEEL_BATCH {
            match self.take_next(cx) {
                Poll::Ready(Some(Ok(TermEvent::Mouse(next)))) if same_wheel(wheel, next) => {
                    wheel = next;
                    count += 1;
                }
                Poll::Ready(other) => {
                    self.pending.push_front(other);
                    break;
                }
                Poll::Pending => break,
            }
        }
        (wheel, count)
    }

    fn poll_discard_typeahead(&mut self, cx: &mut Context<'_>) {
        self.pending.retain(|item| !is_typeahead_item(item));
        for _ in 0..MAX_TYPEAHEAD_DRAIN {
            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(item) => {
                    let terminal = matches!(item, None | Some(Err(_)));
                    if !is_typeahead_item(&item) {
                        self.pending.push_back(item);
                    }
                    if terminal {
                        break;
                    }
                }
                Poll::Pending => break,
            }
        }
    }

    async fn discard_typeahead(&mut self) {
        std::future::poll_fn(|cx| {
            self.poll_discard_typeahead(cx);
            Poll::Ready(())
        })
        .await;
    }
}

impl<S> Stream for EventBatcher<S>
where
    S: Stream<Item = io::Result<TermEvent>> + Unpin,
{
    type Item = io::Result<TerminalInput>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let first = match self.take_next(cx) {
            Poll::Ready(item) => item,
            Poll::Pending => return Poll::Pending,
        };
        let item = match first {
            Some(Ok(TermEvent::Mouse(event))) if is_wheel(event.kind) => {
                let (event, count) = self.drain_wheel(cx, event);
                Some(Ok(TerminalInput::Wheel { event, count }))
            }
            Some(Ok(event)) => Some(Ok(TerminalInput::Event(event))),
            Some(Err(error)) => Some(Err(error)),
            None => None,
        };
        Poll::Ready(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton};
    use std::collections::VecDeque;

    struct MockStream {
        polls: VecDeque<Poll<Option<io::Result<TermEvent>>>>,
    }

    impl MockStream {
        fn new(polls: Vec<Poll<Option<io::Result<TermEvent>>>>) -> Self {
            Self {
                polls: polls.into(),
            }
        }
    }

    impl Stream for MockStream {
        type Item = io::Result<TermEvent>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.polls.pop_front().unwrap_or(Poll::Ready(None))
        }
    }

    fn wheel(kind: MouseEventKind, col: u16, row: u16, modifiers: KeyModifiers) -> TermEvent {
        TermEvent::Mouse(MouseEvent {
            kind,
            column: col,
            row,
            modifiers,
        })
    }

    fn ready(event: TermEvent) -> Poll<Option<io::Result<TermEvent>>> {
        Poll::Ready(Some(Ok(event)))
    }

    fn poll_once(
        batcher: &mut EventBatcher<MockStream>,
    ) -> Poll<Option<io::Result<TerminalInput>>> {
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        Pin::new(batcher).poll_next(&mut cx)
    }

    #[test]
    fn coalesces_consecutive_same_direction_wheel_events_and_stops_at_pending() {
        let first = wheel(MouseEventKind::ScrollUp, 5, 10, KeyModifiers::NONE);
        let second = wheel(MouseEventKind::ScrollUp, 6, 11, KeyModifiers::NONE);
        let third = wheel(MouseEventKind::ScrollUp, 7, 12, KeyModifiers::NONE);
        let fourth = wheel(MouseEventKind::ScrollUp, 8, 13, KeyModifiers::NONE);
        let mut batcher = EventBatcher::new(MockStream::new(vec![
            ready(first),
            ready(second),
            ready(third.clone()),
            Poll::Pending,
            ready(fourth.clone()),
        ]));

        let batch = poll_once(&mut batcher);
        let TermEvent::Mouse(expected_third) = third else {
            unreachable!()
        };
        assert!(matches!(
            batch,
            Poll::Ready(Some(Ok(TerminalInput::Wheel { event, count: 3 }))) if event == expected_third
        ));

        let next = poll_once(&mut batcher);
        let TermEvent::Mouse(expected_fourth) = fourth else {
            unreachable!()
        };
        assert!(matches!(
            next,
            Poll::Ready(Some(Ok(TerminalInput::Wheel { event, count: 1 }))) if event == expected_fourth
        ));
    }

    #[test]
    fn flushes_separately_on_direction_modifier_key_click_or_drag_boundaries() {
        let up = wheel(MouseEventKind::ScrollUp, 10, 5, KeyModifiers::NONE);
        let shift_up = wheel(MouseEventKind::ScrollUp, 10, 5, KeyModifiers::SHIFT);
        let down = wheel(MouseEventKind::ScrollDown, 10, 5, KeyModifiers::NONE);
        let key = TermEvent::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        let drag = TermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 12,
            row: 6,
            modifiers: KeyModifiers::NONE,
        });
        let click = TermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });

        let mut batcher = EventBatcher::new(MockStream::new(vec![
            ready(click.clone()),
            ready(up.clone()),
            ready(up.clone()),
            ready(shift_up.clone()),
            ready(down.clone()),
            ready(down.clone()),
            ready(down.clone()),
            ready(drag.clone()),
            ready(up.clone()),
            ready(key.clone()),
        ]));

        let mut out = Vec::new();
        while let Poll::Ready(Some(Ok(item))) = poll_once(&mut batcher) {
            out.push(item);
        }

        let TermEvent::Mouse(up_m) = up else {
            unreachable!()
        };
        let TermEvent::Mouse(shift_up_m) = shift_up else {
            unreachable!()
        };
        let TermEvent::Mouse(down_m) = down else {
            unreachable!()
        };
        assert_eq!(
            out,
            vec![
                TerminalInput::Event(click),
                TerminalInput::Wheel {
                    event: up_m,
                    count: 2
                },
                TerminalInput::Wheel {
                    event: shift_up_m,
                    count: 1
                },
                TerminalInput::Wheel {
                    event: down_m,
                    count: 3
                },
                TerminalInput::Event(drag),
                TerminalInput::Wheel {
                    event: up_m,
                    count: 1
                },
                TerminalInput::Event(key),
            ]
        );
    }

    #[test]
    fn bounds_wheel_batch_size_and_preserves_trailing_error_and_eof() {
        let up = wheel(MouseEventKind::ScrollUp, 4, 4, KeyModifiers::NONE);
        let mut polls: Vec<_> = (0..MAX_WHEEL_BATCH + 5)
            .map(|_| ready(up.clone()))
            .collect();
        polls.push(Poll::Ready(Some(Err(io::Error::other("boom")))));
        polls.push(Poll::Ready(None));
        let mut batcher = EventBatcher::new(MockStream::new(polls));

        assert!(matches!(
            poll_once(&mut batcher),
            Poll::Ready(Some(Ok(TerminalInput::Wheel { count, .. }))) if count == MAX_WHEEL_BATCH
        ));
        assert!(matches!(
            poll_once(&mut batcher),
            Poll::Ready(Some(Ok(TerminalInput::Wheel { count: 5, .. })))
        ));
        assert!(matches!(
            poll_once(&mut batcher),
            Poll::Ready(Some(Err(error))) if error.to_string() == "boom"
        ));
        assert!(matches!(poll_once(&mut batcher), Poll::Ready(None)));
    }

    #[test]
    fn coalesced_wheel_burst_scrolls_and_preserves_drag_selection_in_app() {
        use tiechui_protocol::{EventKind, Item, ItemId, KnownItem, Thread, ThreadId, TurnId};

        let mut app = App::new(
            Theme::fixture(crate::palette::ColorLevel::TrueColor, false),
            80,
            Options::default(),
        );
        app.resize(80, 24);
        let body = (0..90)
            .map(|i| format!("WHEEL_ROW_{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        for kind in [
            EventKind::ThreadStarted {
                thread: Thread {
                    id: ThreadId("t".into()),
                    epoch: SessionEpoch(0),
                    turns: vec![],
                },
                replay: false,
            },
            EventKind::ItemCompleted {
                turn_id: TurnId("turn1".into()),
                item: Item::Known(KnownItem::AssistantMessage {
                    id: ItemId("a1".into()),
                    text: body,
                }),
            },
        ] {
            app.event(Event {
                submission_id: None,
                thread_id: ThreadId("t".into()),
                epoch: SessionEpoch(0),
                event: kind,
            });
        }
        let render = |app: &mut App| -> String {
            app.main_frame()
                .0
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let initial = render(&mut app);
        assert!(initial.contains("WHEEL_ROW_89") && !initial.contains("WHEEL_ROW_00"));

        let up = wheel(MouseEventKind::ScrollUp, 15, 10, KeyModifiers::NONE);
        let burst: Vec<_> = (0..20).map(|_| ready(up.clone())).collect();
        let mut batcher = EventBatcher::new(MockStream::new(burst));
        let mut batches = 0;
        while let Poll::Ready(Some(Ok(input))) = poll_once(&mut batcher) {
            batches += 1;
            if let TerminalInput::Wheel { event, count } = input {
                assert_eq!(count, 20);
                dispatch_wheel(&mut app, event, count);
            }
        }
        assert_eq!(batches, 1);
        let scrolled = render(&mut app);
        assert!(!scrolled.contains("WHEEL_ROW_89"));

        let down = wheel(MouseEventKind::ScrollDown, 15, 10, KeyModifiers::NONE);
        dispatch_wheel(
            &mut app,
            match down {
                TermEvent::Mouse(m) => m,
                _ => unreachable!(),
            },
            25,
        );
        let bottom = render(&mut app);
        let row89 = bottom
            .lines()
            .position(|l| l.contains("WHEEL_ROW_89"))
            .expect("WHEEL_ROW_89 visible");
        let press = TermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 20,
            row: row89 as u16,
            modifiers: KeyModifiers::NONE,
        });
        let release = TermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        let mut drag_polls = vec![ready(press)];
        drag_polls.extend((0..10).map(|_| ready(up.clone())));
        drag_polls.push(ready(release));
        let mut drag_batcher = EventBatcher::new(MockStream::new(drag_polls));
        let mut step = 0;
        while let Poll::Ready(Some(Ok(input))) = poll_once(&mut drag_batcher) {
            step += 1;
            match input {
                TerminalInput::Wheel { event, count } => {
                    assert_eq!(count, 10);
                    dispatch_wheel(&mut app, event, count);
                    assert!(app.take_copy().is_none(), "no copy before release");
                }
                TerminalInput::Event(TermEvent::Mouse(event)) => app.mouse(event),
                _ => unreachable!(),
            }
            let _ = render(&mut app);
        }
        assert_eq!(step, 3);
        let copied = app.take_copy().expect("copied cross-screen selection");
        assert!(copied.contains("WHEEL_ROW_89"), "{copied}");
        assert!(copied.lines().count() > 20, "{copied}");
    }

    fn poll_ok(batcher: &mut EventBatcher<MockStream>) -> Poll<Option<TerminalInput>> {
        poll_once(batcher).map(|item| item.map(Result::unwrap))
    }

    #[tokio::test]
    async fn discard_typeahead_drops_queued_keys_and_pastes_while_preserving_focus_and_resize() {
        let stale_key = TermEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        let stale_paste = TermEvent::Paste("queued".into());
        let focus = TermEvent::FocusLost;
        let resize = TermEvent::Resize(120, 40);
        let fresh_key = TermEvent::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));

        let mut batcher = EventBatcher::new(MockStream::new(vec![
            ready(stale_key),
            ready(focus.clone()),
            ready(stale_paste),
            ready(resize.clone()),
            Poll::Pending,
            ready(fresh_key.clone()),
        ]));

        batcher.discard_typeahead().await;

        assert_eq!(
            poll_ok(&mut batcher),
            Poll::Ready(Some(TerminalInput::Event(focus)))
        );
        assert_eq!(
            poll_ok(&mut batcher),
            Poll::Ready(Some(TerminalInput::Event(resize)))
        );
        assert_eq!(
            poll_ok(&mut batcher),
            Poll::Ready(Some(TerminalInput::Event(fresh_key)))
        );
    }

    #[tokio::test]
    async fn drain_wheel_respects_pending_order_after_discard_typeahead() {
        let stale_key = TermEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        let scroll1 = wheel(MouseEventKind::ScrollUp, 5, 5, KeyModifiers::NONE);
        let focus = TermEvent::FocusLost;
        let scroll2 = wheel(MouseEventKind::ScrollUp, 6, 6, KeyModifiers::NONE);

        let mut batcher = EventBatcher::new(MockStream::new(vec![
            ready(stale_key),
            ready(scroll1.clone()),
            ready(focus.clone()),
            Poll::Pending,
            ready(scroll2.clone()),
            Poll::Pending,
        ]));

        batcher.discard_typeahead().await;

        let TermEvent::Mouse(scroll1_m) = scroll1 else {
            unreachable!()
        };
        let TermEvent::Mouse(scroll2_m) = scroll2 else {
            unreachable!()
        };

        assert_eq!(
            poll_ok(&mut batcher),
            Poll::Ready(Some(TerminalInput::Wheel {
                event: scroll1_m,
                count: 1,
            }))
        );
        assert_eq!(
            poll_ok(&mut batcher),
            Poll::Ready(Some(TerminalInput::Event(focus)))
        );
        assert_eq!(
            poll_ok(&mut batcher),
            Poll::Ready(Some(TerminalInput::Wheel {
                event: scroll2_m,
                count: 1,
            }))
        );
    }
}
