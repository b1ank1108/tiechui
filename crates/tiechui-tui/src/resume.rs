//! The resume picker on the alternate screen: search, This folder/All and Updated/Created,
//! the sessions beside the selected one's turns (above them on narrow terminals), and the
//! read-only full conversation. Its reads run in the host loop and are tagged with the
//! picker's generation, so a closed or replaced picker never sees late results.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::text::{Line, Span};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use unicode_segmentation::UnicodeSegmentation;

use crate::prompt::Input;
use crate::sheet;
use crate::status::compact_path;
use crate::theme::Theme;
use crate::tools::{self, Tool, plain};
use crate::{markdown, wrap};

/// The narrowest terminal that shows the sessions beside the conversation.
const SPLIT: usize = 100;
const MARGIN: usize = 2;
const REPLY_LINES: usize = 4;
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Open,
    Pick(PathBuf),
    Cancel,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MouseOutcome {
    Pass,
    Handled(Outcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    ThisFolder,
    All,
    Updated,
    Created,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitTarget {
    Control(Control),
    Row(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HitRegion {
    row: usize,
    start: usize,
    end: usize,
    target: HitTarget,
}

impl HitRegion {
    fn contains(&self, row: usize, column: usize) -> bool {
        self.row == row && (self.start..self.end).contains(&column)
    }
}

struct Toolbar {
    spans: Vec<Span<'static>>,
    width: usize,
    controls: [(Control, usize, usize); 4],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    /// Sessions in the working directory, or in every directory.
    List {
        all: bool,
    },
    Preview(PathBuf),
}

/// Reads for one picker, cancelled when it closes.
pub struct Reads {
    pub generation: u64,
    pub cancel: CancellationToken,
    pub reads: Vec<Read>,
}

/// Storage-independent session information supplied by the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub path: PathBuf,
    pub id: String,
    pub cwd: PathBuf,
    pub created_at: u64,
    pub modified: u64,
    pub first_message: String,
    pub text: String,
    pub runtime: Option<String>,
    pub worktree: bool,
}

impl Summary {
    pub fn external_runtime(&self) -> Option<&str> {
        external_runtime(self.runtime.as_deref())
    }
}

/// The runtime id of a session an external runtime owns; `None` for native sessions.
pub fn external_runtime(runtime: Option<&str>) -> Option<&str> {
    runtime
        .map(str::trim)
        .filter(|rt| !rt.is_empty() && *rt != tiechui_protocol::DEFAULT_RUNTIME)
}

/// Terminal refusal message shared by the TUI picker and CLI `--resume`.
pub fn external_runtime_notice(runtime: &str) -> String {
    format!("Cannot resume {runtime} session in terminal; open it in the desktop app.")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    User(String),
    Assistant(String),
    /// A tool the assistant called.
    Call {
        name: String,
        arguments: Value,
    },
    /// What a tool returned.
    Output(String),
    /// A compaction's summary of the messages it replaced.
    Compaction(String),
    Notice(String),
}

pub enum Loaded {
    List {
        all: bool,
        sessions: Result<Vec<Summary>, String>,
    },
    Preview {
        path: PathBuf,
        parts: Result<Vec<Part>, String>,
    },
}

enum Preview {
    Loading,
    Ready(Vec<Part>),
    Failed(String),
}

/// The full conversation, shown once its read is ready.
struct Full {
    path: PathBuf,
    title: String,
    id: String,
    ready: bool,
}

pub struct Resume {
    pub generation: u64,
    cancel: CancellationToken,
    /// Opened at startup: leaving starts a new session.
    fresh: bool,
    cwd: PathBuf,
    home: Option<PathBuf>,
    reference: u64,
    query: Input,
    all: bool,
    created: bool,
    sort_focused: bool,
    lists: [Option<Vec<Summary>>; 2],
    loading: [bool; 2],
    previews: HashMap<PathBuf, Preview>,
    /// Indices into the current list, in display order.
    filtered: Vec<usize>,
    selected: usize,
    /// Whether the user moved the selection, which then survives sessions arriving.
    touched: bool,
    top: usize,
    height: usize,
    full: Option<Full>,
    scroll: usize,
    lines: usize,
    error: Option<String>,
    reads: Vec<Read>,
    hits: Vec<HitRegion>,
    last_click: Option<(PathBuf, Instant)>,
    pressed_hit: bool,
}

impl Drop for Resume {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Resume {
    /// `reference` is the current time in Unix milliseconds, for relative dates.
    pub fn new(
        generation: u64,
        fresh: bool,
        cwd: PathBuf,
        home: Option<PathBuf>,
        reference: u64,
    ) -> Self {
        Self {
            generation,
            cancel: CancellationToken::new(),
            fresh,
            cwd,
            home,
            reference,
            query: Input::default(),
            all: false,
            created: false,
            sort_focused: false,
            lists: [None, None],
            loading: [true, false],
            previews: HashMap::new(),
            filtered: Vec::new(),
            selected: 0,
            touched: false,
            top: 0,
            height: 10,
            full: None,
            scroll: 0,
            lines: 0,
            error: None,
            reads: vec![Read::List { all: false }],
            hits: Vec::new(),
            last_click: None,
            pressed_hit: false,
        }
    }

    /// Cancelled when the picker closes.
    pub fn cancel(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn full_view(&self) -> bool {
        self.full.is_some()
    }

    pub fn take_reads(&mut self) -> Vec<Read> {
        if self.full.is_none() {
            self.follow();
        }
        std::mem::take(&mut self.reads)
    }

    pub fn loaded(&mut self, loaded: Loaded) {
        match loaded {
            Loaded::List { all, sessions } => {
                self.loading[usize::from(all)] = false;
                match sessions {
                    Ok(sessions) => {
                        self.lists[usize::from(all)] = Some(sessions);
                        if all == self.all {
                            self.last_click = None;
                            self.reconcile(true);
                            self.follow();
                        }
                    }
                    Err(error) if all == self.all => {
                        self.error =
                            Some(format!("Failed to load sessions: {}", single_line(&error)));
                    }
                    Err(_) => {}
                }
            }
            Loaded::Preview { path, parts } => {
                // A preview dropped since it was asked for is not wanted any more.
                let Some(preview) = self.previews.get_mut(&path) else {
                    return;
                };
                let waiting = self
                    .full
                    .as_mut()
                    .filter(|full| full.path == path && !full.ready);
                match parts {
                    Ok(parts) => {
                        *preview = Preview::Ready(parts);
                        if let Some(full) = waiting {
                            full.ready = true;
                            self.scroll = 0;
                        }
                    }
                    Err(error) => {
                        let error = single_line(&error);
                        if waiting.is_some() {
                            self.full = None;
                            self.error = Some(format!("Failed to read conversation: {error}"));
                        }
                        *preview = Preview::Failed(error);
                    }
                }
            }
        }
    }

    fn list(&self) -> &[Summary] {
        self.lists[usize::from(self.all)]
            .as_deref()
            .unwrap_or_default()
    }

    fn current(&self) -> Option<&Summary> {
        self.filtered
            .get(self.selected)
            .and_then(|index| self.list().get(*index))
    }

    fn reconcile(&mut self, preserve: bool) {
        let path = self.current().map(|s| s.path.clone());
        self.refilter(preserve, path);
    }

    /// Refilters, staying on `path` when the user moved the selection.
    fn refilter(&mut self, preserve: bool, path: Option<PathBuf>) {
        let keep = preserve && self.touched;
        let path = path.filter(|_| keep);
        self.filtered = matches(self.list(), self.query.text(), self.created);
        let list = self.list();
        let found = path.and_then(|path| self.filtered.iter().position(|i| list[*i].path == path));
        let wanted = if keep { self.selected } else { 0 };
        self.selected = found.unwrap_or(wanted.min(self.filtered.len().saturating_sub(1)));
        if !preserve {
            self.top = 0;
            self.touched = false;
        }
    }

    fn request(&mut self, path: &Path) {
        if matches!(self.previews.get(path), None | Some(Preview::Failed(_))) {
            self.previews.insert(path.to_owned(), Preview::Loading);
            self.reads.push(Read::Preview(path.to_owned()));
        }
    }

    /// Asks once for the selected session's conversation, shown under the list.
    fn follow(&mut self) {
        if let Some(path) = self.current().map(|s| s.path.clone())
            && !self.previews.contains_key(&path)
        {
            self.request(&path);
        }
    }

    fn request_list(&mut self, all: bool) {
        let scope = usize::from(all);
        if self.lists[scope].is_none() && !self.loading[scope] {
            self.loading[scope] = true;
            self.reads.push(Read::List { all });
        }
    }

    fn set_scope(&mut self, all: bool) {
        self.sort_focused = false;
        self.error = None;
        if self.all == all {
            self.request_list(all);
            return;
        }
        self.touched = true;
        let path = self.current().map(|s| s.path.clone());
        self.all = all;
        self.request_list(all);
        self.refilter(true, path);
        self.top = 0;
        self.follow();
    }

    fn set_sort(&mut self, created: bool) {
        self.sort_focused = true;
        self.error = None;
        if self.created == created {
            return;
        }
        self.touched = true;
        let path = self.current().map(|s| s.path.clone());
        self.created = created;
        self.refilter(true, path);
        self.top = 0;
        self.follow();
    }

    fn toggle_option(&mut self) {
        if self.sort_focused {
            self.set_sort(!self.created);
        } else {
            self.set_scope(!self.all);
        }
    }

    pub fn paste(&mut self, text: &str) {
        if self.full.is_none() {
            self.last_click = None;
            self.query.paste(text);
            self.reconcile(false);
            self.follow();
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            return Outcome::Quit;
        }
        self.last_click = None;
        self.pressed_hit = false;
        self.error = None;
        if key.code == KeyCode::Esc {
            if self.full.take().is_none() {
                if self.query.text().is_empty() {
                    return Outcome::Cancel;
                }
                self.touched = true;
                self.query.clear();
                self.reconcile(true);
                self.follow();
            } else {
                self.lines = 0;
            }
            return Outcome::Open;
        }
        if let Some(full) = &self.full {
            if full.ready {
                let page = self.height.max(1);
                match key.code {
                    KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
                    KeyCode::Down => self.scroll += 1,
                    KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page),
                    KeyCode::Char('u') if control => self.scroll = self.scroll.saturating_sub(page),
                    KeyCode::PageDown => self.scroll += page,
                    KeyCode::Char('d') if control => self.scroll += page,
                    KeyCode::Home => self.scroll = 0,
                    KeyCode::End => self.scroll = self.lines,
                    _ => {}
                }
            }
            return Outcome::Open;
        }
        let step = self.height.max(1);
        let last = self.filtered.len().saturating_sub(1);
        match key.code {
            KeyCode::Enter => return self.pick_current(),
            KeyCode::Tab | KeyCode::BackTab => self.sort_focused = !self.sort_focused,
            KeyCode::Left | KeyCode::Right => self.toggle_option(),
            KeyCode::Char('t') if control => {
                self.touched = true;
                if let Some(session) = self.current() {
                    let full = Full {
                        path: session.path.clone(),
                        title: title(session),
                        id: session.id.clone(),
                        ready: matches!(self.previews.get(&session.path), Some(Preview::Ready(_))),
                    };
                    self.request(&full.path.clone());
                    self.full = Some(full);
                    self.scroll = 0;
                    self.lines = 0;
                    self.hits.clear();
                }
            }
            KeyCode::Up => self.select(self.selected.saturating_sub(1)),
            KeyCode::Down => self.select(self.selected + 1),
            KeyCode::PageUp => self.select(self.selected.saturating_sub(step)),
            KeyCode::Char('u') if control => self.select(self.selected.saturating_sub(step)),
            KeyCode::PageDown => self.select(self.selected + step),
            KeyCode::Char('d') if control => self.select(self.selected + step),
            KeyCode::Home => self.select(0),
            KeyCode::End => self.select(last),
            _ => {
                if self.query.key(&key) {
                    self.reconcile(false);
                }
            }
        }
        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
        self.follow();
        Outcome::Open
    }

    fn pick_session(&mut self, index: usize) -> Outcome {
        let Some(session) = self.filtered.get(index).and_then(|i| self.list().get(*i)) else {
            return Outcome::Open;
        };
        if let Some(runtime) = session.external_runtime() {
            self.error = Some(external_runtime_notice(runtime));
            return Outcome::Open;
        }
        Outcome::Pick(session.path.clone())
    }

    fn pick_current(&mut self) -> Outcome {
        self.pick_session(self.selected)
    }

    fn select(&mut self, index: usize) {
        self.touched = true;
        self.selected = index;
    }

    fn hit_at(&self, row: usize, column: usize) -> Option<HitTarget> {
        self.hits
            .iter()
            .find(|region| region.contains(row, column))
            .map(|region| region.target.clone())
    }

    pub fn mouse(&mut self, event: MouseEvent, now: Instant) -> MouseOutcome {
        match event.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.pressed_hit = false;
                self.last_click = None;
                self.error = None;
                self.wheel(event.kind == MouseEventKind::ScrollUp);
                MouseOutcome::Handled(Outcome::Open)
            }
            MouseEventKind::Down(MouseButton::Left) => self.left_down(event, now),
            MouseEventKind::Drag(MouseButton::Left) if self.pressed_hit => {
                MouseOutcome::Handled(Outcome::Open)
            }
            MouseEventKind::Up(MouseButton::Left) if self.pressed_hit => {
                self.pressed_hit = false;
                MouseOutcome::Handled(Outcome::Open)
            }
            MouseEventKind::Down(_) => {
                self.pressed_hit = false;
                self.last_click = None;
                MouseOutcome::Pass
            }
            _ => MouseOutcome::Pass,
        }
    }

    fn left_down(&mut self, event: MouseEvent, now: Instant) -> MouseOutcome {
        let target = (self.full.is_none() && !event.modifiers.contains(KeyModifiers::SHIFT))
            .then(|| self.hit_at(usize::from(event.row), usize::from(event.column)))
            .flatten();
        let Some(target) = target else {
            self.pressed_hit = false;
            self.last_click = None;
            return MouseOutcome::Pass;
        };
        self.pressed_hit = true;
        self.error = None;
        match target {
            HitTarget::Control(control) => {
                self.last_click = None;
                self.activate_control(control);
                MouseOutcome::Handled(Outcome::Open)
            }
            HitTarget::Row(path) => MouseOutcome::Handled(self.click_row(path, now)),
        }
    }

    fn activate_control(&mut self, control: Control) {
        match control {
            Control::ThisFolder => self.set_scope(false),
            Control::All => self.set_scope(true),
            Control::Updated => self.set_sort(false),
            Control::Created => self.set_sort(true),
        }
    }

    fn click_row(&mut self, path: PathBuf, now: Instant) -> Outcome {
        let list = self.list();
        let Some(index) = self.filtered.iter().position(|i| list[*i].path == path) else {
            self.last_click = None;
            return Outcome::Open;
        };
        self.select(index);
        self.follow();
        let double = self.last_click.as_ref().is_some_and(|(last, at)| {
            *last == path && now.saturating_duration_since(*at) <= DOUBLE_CLICK_WINDOW
        });
        if double {
            self.last_click = None;
            return self.pick_session(index);
        }
        self.last_click = Some((path, now));
        Outcome::Open
    }

    fn wheel(&mut self, up: bool) {
        if let Some(full) = &self.full {
            if full.ready {
                if up {
                    self.scroll = self.scroll.saturating_sub(3);
                } else {
                    self.scroll = self.scroll.saturating_add(3);
                    if self.lines > 0 {
                        self.scroll = self.scroll.min(self.lines.saturating_sub(self.height));
                    }
                }
            }
            return;
        }
        if self.filtered.is_empty() {
            return;
        }
        let last = self.filtered.len().saturating_sub(1);
        let next = if up {
            self.selected.saturating_sub(1)
        } else {
            (self.selected + 1).min(last)
        };
        self.select(next);
    }

    /// Exactly `rows` lines, or fewer on the smallest terminals.
    pub fn render(&mut self, width: usize, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        self.hits.clear();
        let width = width.max(1);
        let inner = width.saturating_sub(MARGIN).max(1);
        let title = self.rule(width, theme);
        if rows < 4 {
            return [title, self.hints(width, theme)][2usize.saturating_sub(rows)..].to_vec();
        }
        let room = rows - 3;
        let mut body = Vec::new();
        if let Some(error) = &self.error
            && room >= 4
        {
            body.push(wrap::fit(
                vec![Span::raw("  "), Span::styled(error.clone(), theme.error)],
                inner,
                true,
            ));
        }
        if self.full.is_none() {
            let header_row = 1 + body.len();
            let header = self.header_rows(header_row, inner, room, theme);
            body.extend(header);
        }
        let height = room.saturating_sub(body.len()).max(1);
        self.height = height;
        let list_row = 1 + body.len();
        let body_end = 1 + room;
        let rest = match &self.full {
            Some(full) if !full.ready => vec![wrap::fit(
                vec![
                    Span::raw("  "),
                    Span::styled("Loading conversation…", theme.dim),
                ],
                width,
                true,
            )],
            Some(full) => {
                let lines = self.conversation(&full.path.clone(), width, theme);
                self.lines = lines.len();
                self.scroll = self.scroll.min(lines.len().saturating_sub(height));
                lines.into_iter().skip(self.scroll).take(height).collect()
            }
            None if self.filtered.is_empty() => vec![wrap::fit(
                vec![Span::raw("  "), Span::styled(self.empty_label(), theme.dim)],
                width,
                true,
            )],
            None => self.sessions(height, width, list_row, body_end, theme),
        };
        body.extend(rest);
        body.resize(room, Line::default());
        let hints = self.hints(width, theme);
        sheet::frame(theme.accent, title, body, hints, width)
    }

    fn empty_label(&self) -> &'static str {
        if self.loading[usize::from(self.all)] {
            "Loading sessions…"
        } else if !self.query.text().is_empty() {
            "No matching sessions"
        } else {
            "No sessions yet"
        }
    }

    fn record_toolbar_hits(
        &mut self,
        row: usize,
        origin: usize,
        limit: usize,
        controls: &[(Control, usize, usize); 4],
    ) {
        for &(control, start, end) in controls {
            let col_start = origin + start;
            let col_end = (origin + end).min(limit);
            if col_start < col_end {
                self.hits.push(HitRegion {
                    row,
                    start: col_start,
                    end: col_end,
                    target: HitTarget::Control(control),
                });
            }
        }
    }

    fn record_row_hits(
        &mut self,
        first_row: usize,
        body_end: usize,
        col_end: usize,
        paths: Vec<PathBuf>,
    ) {
        for (offset, path) in paths.into_iter().enumerate() {
            let row = first_row + offset;
            if row >= body_end {
                break;
            }
            self.hits.push(HitRegion {
                row,
                start: 0,
                end: col_end,
                target: HitTarget::Row(path),
            });
        }
    }

    fn header_rows(
        &mut self,
        row: usize,
        inner: usize,
        room: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let mut rows = Vec::new();
        let toolbar = self.toolbar(theme);
        if inner >= toolbar.width + 24 {
            let search = self.search(inner - toolbar.width - 2, theme);
            let origin = inner - toolbar.width;
            self.record_toolbar_hits(row, origin, inner, &toolbar.controls);
            rows.push(sheet::split(search, toolbar.spans, inner));
        } else {
            rows.push(wrap::fit(self.search(inner, theme), inner, true));
            if room >= 8 {
                let mut line = vec![Span::raw("  ")];
                line.extend(toolbar.spans);
                let total = 2 + toolbar.width;
                let limit = if total > inner {
                    inner.saturating_sub(1)
                } else {
                    inner
                };
                self.record_toolbar_hits(row + 1, 2, limit, &toolbar.controls);
                rows.push(wrap::fit(line, inner, true));
            }
        }
        if room >= 6 {
            rows.push(Line::default());
        }
        rows
    }

    fn rule(&self, width: usize, theme: &Theme) -> Line<'static> {
        if let Some(full) = &self.full {
            let mut title = sheet::title("Transcript");
            title.extend([
                Span::styled(" · ", theme.dim),
                Span::raw(full.title.clone()),
            ]);
            let meta = vec![Span::styled(full.id.clone(), theme.dim)];
            return sheet::rule(theme.accent, &[title], &[meta], width);
        }
        let folder = if self.all {
            "all folders".to_owned()
        } else {
            compact_path(&self.cwd, self.home.as_deref())
        };
        let count = self.lists[usize::from(self.all)].is_some().then(|| {
            let count = self.filtered.len();
            format!("{count} {}", plural(count, "session"))
        });
        let meta = [Some(folder).filter(|f| !f.is_empty()), count]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        sheet::rule(
            theme.accent,
            &[sheet::title("Resume")],
            &[vec![Span::styled(meta, theme.dim)]],
            width,
        )
    }

    fn hints(&self, width: usize, theme: &Theme) -> Line<'static> {
        let inner = width.saturating_sub(MARGIN).max(1);
        if self.full.is_some() {
            let position = format!("{} / {}", self.scroll + 1, self.lines.max(1));
            return sheet::hints(
                theme,
                &[
                    ("↑↓", "scroll"),
                    ("pgup/pgdn", "page"),
                    ("home/end", "jump"),
                    ("esc", "back"),
                ],
                Some(&position),
                inner,
            );
        }
        let back = if self.fresh { "start new" } else { "back" };
        let position = (!self.filtered.is_empty())
            .then(|| format!("{} / {}", self.selected + 1, self.filtered.len()));
        sheet::hints(
            theme,
            &[
                ("enter", "resume"),
                ("tab", "scope/sort"),
                ("←→", "toggle"),
                ("ctrl+t", "transcript"),
                ("esc", back),
            ],
            position.as_deref(),
            inner,
        )
    }

    fn search(&self, width: usize, theme: &Theme) -> Vec<Span<'static>> {
        if self.query.text().is_empty() {
            return vec![
                Span::raw("  "),
                Span::styled("Search  ", theme.dim),
                Span::styled("type to filter…", theme.dim.add_modifier(Modifier::ITALIC)),
            ];
        }
        let room = width.saturating_sub(10);
        let (before, after) = self.query.text().split_at(self.query.cursor());
        let mut after = after.graphemes(true);
        let under = after.next().unwrap_or(" ").to_owned();
        let mut before = before.to_owned();
        while !before.is_empty() && wrap::width(&before) + wrap::width(&under) > room {
            before.remove(0);
        }
        let mut after = after.as_str().to_owned();
        while !after.is_empty()
            && wrap::width(&before) + wrap::width(&under) + wrap::width(&after) > room
        {
            after.pop();
        }
        vec![
            Span::raw("  "),
            Span::styled("Search  ", theme.dim),
            Span::raw(before),
            Span::styled(under, Style::default().add_modifier(Modifier::REVERSED)),
            Span::raw(after),
        ]
    }

    fn toolbar(&self, theme: &Theme) -> Toolbar {
        let (mut spans, scope_controls, mut col) = toolbar_group(
            "Scope",
            [("This folder", Control::ThisFolder), ("All", Control::All)],
            self.all,
            !self.sort_focused,
            theme,
            0,
        );
        spans.push(Span::raw("    "));
        col += 4;
        let (sort_spans, sort_controls, width) = toolbar_group(
            "Sort",
            [("Updated", Control::Updated), ("Created", Control::Created)],
            self.created,
            self.sort_focused,
            theme,
            col,
        );
        spans.extend(sort_spans);
        Toolbar {
            spans,
            width,
            controls: [
                scope_controls[0],
                scope_controls[1],
                sort_controls[0],
                sort_controls[1],
            ],
        }
    }

    fn sessions(
        &mut self,
        height: usize,
        width: usize,
        list_row: usize,
        body_end: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        if width >= SPLIT && height >= 6 {
            return self.columns(height, width, list_row, body_end, theme);
        }
        let pane = height >= 9;
        let reserve = if pane { height / 2 } else { 0 };
        let shown = self.scroll_to(height.saturating_sub(reserve), 1);
        let visible = self.visible(shown);
        let paths: Vec<PathBuf> = visible.iter().map(|s| s.path.clone()).collect();
        let folders = self.narrow_folders(&visible, width);
        let folder_width = folders
            .iter()
            .map(|folder| wrap::width(folder))
            .max()
            .unwrap_or(0)
            .min(28);
        let dates: Vec<String> = visible.iter().map(|s| self.when(s)).collect();
        let date_width = dates
            .iter()
            .map(|date| wrap::width(date))
            .max()
            .unwrap_or(0);
        let mut lines: Vec<Line<'static>> = visible
            .iter()
            .enumerate()
            .map(|(offset, session)| {
                let selected = self.top + offset == self.selected;
                let tone = if selected { theme.secondary } else { theme.dim };
                let right = narrow_meta(
                    folders.get(offset).map(String::as_str),
                    folder_width,
                    &dates[offset],
                    date_width,
                    tone,
                );
                session_row(session, right, width, selected, theme)
            })
            .collect();
        if pane {
            let preview_rows = height.saturating_sub(shown + 2);
            lines.extend(self.narrow_preview(width, preview_rows, theme));
        }
        self.record_row_hits(list_row, body_end, width, paths);
        lines
    }

    fn narrow_folders(&self, visible: &[&Summary], width: usize) -> Vec<String> {
        if !self.all {
            return Vec::new();
        }
        let home = self.home.as_deref();
        visible
            .iter()
            .map(|session| match session.cwd.file_name() {
                Some(name) if width < 80 => name.to_string_lossy().into_owned(),
                _ => compact_path(&session.cwd, home),
            })
            .collect()
    }

    fn narrow_preview(&self, width: usize, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut lines = vec![Line::default()];
        let Some(session) = self.current() else {
            return lines;
        };
        let mut meta = session_meta_tags(session);
        meta.extend(self.turn_count(&session.path));
        if let Some(created) = self.distinct_created(session) {
            meta.push(format!("created {created}"));
        }
        let inner = width.saturating_sub(MARGIN * 2).max(1);
        let metas = if meta.is_empty() {
            Vec::new()
        } else {
            vec![vec![Span::styled(meta.join(" · "), theme.dim)]]
        };
        let mut header = vec![Span::raw("  ")];
        header.extend(
            sheet::rule(
                theme.separator,
                &[vec![Span::styled(
                    "Preview",
                    theme.secondary.add_modifier(Modifier::BOLD),
                )]],
                &metas,
                inner,
            )
            .spans,
        );
        lines.push(wrap::fit(header, width, true));
        lines.extend(
            self.digest(&session.path, inner, rows, theme)
                .into_iter()
                .map(|line| {
                    if line.spans.is_empty() {
                        line
                    } else {
                        let mut spans = vec![Span::raw("  ")];
                        spans.extend(line.spans);
                        wrap::fit(spans, width, true)
                    }
                }),
        );
        lines
    }

    fn columns(
        &mut self,
        height: usize,
        width: usize,
        list_row: usize,
        body_end: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let left = width * 42 / 100;
        let right = width.saturating_sub(left + 5).max(1);
        let content_width = left.saturating_sub(4).max(1);
        let shown = self.scroll_to(height, 1);
        let visible = self.visible(shown);
        let paths: Vec<PathBuf> = visible.iter().map(|s| s.path.clone()).collect();
        let rows: Vec<Line<'static>> = visible
            .into_iter()
            .enumerate()
            .map(|(offset, session)| {
                let selected = self.top + offset == self.selected;
                let tone = if selected { theme.secondary } else { theme.dim };
                let meta = self.wide_meta(session, content_width);
                session_row(
                    session,
                    vec![Span::styled(meta, tone)],
                    left,
                    selected,
                    theme,
                )
            })
            .collect();
        let detail = self.detail(right, height, theme);
        self.record_row_hits(list_row, body_end, left, paths);
        (0..height)
            .map(|index| {
                let mut line = rows
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| Line::from(" ".repeat(left)));
                line.spans.push(Span::styled("│", theme.separator));
                if let Some(row) = detail.get(index)
                    && !row.spans.is_empty()
                {
                    line.spans.push(Span::raw("  "));
                    line.spans
                        .extend(wrap::fit(row.spans.clone(), right, true).spans);
                }
                line
            })
            .collect()
    }

    fn wide_meta(&self, session: &Summary, content_width: usize) -> String {
        let when = self.when(session);
        let cap = content_width
            .saturating_sub(wrap::width(&when) + 15)
            .min(12);
        match self.short_folder(&session.cwd, cap) {
            Some(folder) => format!("{folder} · {when}"),
            None => when,
        }
    }

    fn short_folder(&self, cwd: &Path, limit: usize) -> Option<String> {
        if !self.all || limit == 0 {
            return None;
        }
        let name = cwd
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| compact_path(cwd, self.home.as_deref()));
        if name.is_empty() {
            return None;
        }
        let fitted = wrap::fit(vec![Span::raw(name)], limit, true);
        Some(
            fitted
                .spans
                .into_iter()
                .map(|span| span.content)
                .collect::<String>(),
        )
    }

    /// Keeps the selection among `rows / per` visible sessions; returns how many there are.
    fn scroll_to(&mut self, rows: usize, per: usize) -> usize {
        let shown = self.filtered.len().min(rows / per).max(1);
        self.height = shown;
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + shown {
            self.top = self.selected + 1 - shown;
        }
        self.top = self.top.min(self.filtered.len().saturating_sub(shown));
        shown
    }

    fn visible(&self, shown: usize) -> Vec<&Summary> {
        let list = self.list();
        let end = (self.top + shown).min(self.filtered.len());
        self.filtered[self.top..end]
            .iter()
            .map(|index| &list[*index])
            .collect()
    }

    fn when(&self, session: &Summary) -> String {
        let time = if self.created {
            session.created_at
        } else {
            session.modified
        };
        relative(time, self.reference)
    }

    /// `N turns`, once the conversation is read.
    fn turn_count(&self, path: &Path) -> Vec<String> {
        match self.previews.get(path) {
            Some(Preview::Ready(parts)) => {
                let count = turns(parts).len();
                vec![format!("{count} {}", plural(count, "turn"))]
            }
            _ => Vec::new(),
        }
    }

    fn distinct_created(&self, session: &Summary) -> Option<String> {
        let updated = relative(session.modified, self.reference);
        let created = relative(session.created_at, self.reference);
        (session.modified != session.created_at && updated != created).then_some(created)
    }

    fn detail_meta(&self, session: &Summary) -> String {
        let mut meta = session_meta_tags(session);
        if self.all {
            let folder = compact_path(&session.cwd, self.home.as_deref());
            if !folder.is_empty() {
                meta.push(folder);
            }
        }
        meta.extend(self.turn_count(&session.path));
        meta.push(format!(
            "updated {}",
            relative(session.modified, self.reference)
        ));
        if let Some(created) = self.distinct_created(session) {
            meta.push(format!("created {created}"));
        }
        meta.join(" · ")
    }

    fn detail(&self, width: usize, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        let Some(session) = self.current() else {
            return Vec::new();
        };
        let title = wrap::wrap(
            &[Span::styled(
                title(session),
                Style::default().add_modifier(Modifier::BOLD),
            )],
            width,
            &[],
            &[],
        );
        let mut lines = clip(title, 2, width);
        lines.push(wrap::fit(
            vec![Span::styled(self.detail_meta(session), theme.dim)],
            width,
            true,
        ));
        lines.push(Line::from(Span::styled("─".repeat(width), theme.separator)));
        lines.push(Line::default());
        let room = rows.saturating_sub(lines.len());
        lines.extend(self.digest(&session.path, width, room, theme));
        lines.truncate(rows);
        lines
    }

    fn digest(&self, path: &Path, width: usize, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        if rows == 0 {
            return Vec::new();
        }
        let notice = |text: String, style: Style| {
            vec![wrap::fit(vec![Span::styled(text, style)], width, true)]
        };
        let parts = match self.previews.get(path) {
            None | Some(Preview::Loading) => {
                return notice("Loading conversation…".into(), theme.dim);
            }
            Some(Preview::Failed(error)) => {
                return notice(format!("Unable to read conversation: {error}"), theme.error);
            }
            Some(Preview::Ready(parts)) => parts,
        };
        let turns = turns(parts);
        if turns.is_empty() {
            return notice("No conversation messages yet.".into(), theme.dim);
        }
        let prompts: Vec<String> = turns
            .iter()
            .filter_map(|turn| turn.user.map(single_line))
            .filter(|text| !text.is_empty())
            .collect();
        let mut reply = latest_reply(parts, width, theme);
        if reply.is_empty() {
            reply = activity_summary(parts, width, theme);
        }
        compose_digest(&prompts, &reply, width, rows, theme)
    }

    /// The whole conversation; tool calls as one row each.
    fn conversation(&self, path: &Path, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let Some(Preview::Ready(parts)) = self.previews.get(path) else {
            return Vec::new();
        };
        let inner = width.saturating_sub(2).max(1);
        let mut lines = Vec::new();
        for part in parts {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            let (marker, rows, user, quiet) = match part {
                Part::User(text) => (
                    Span::styled(
                        "› ",
                        Style::default().add_modifier(Modifier::BOLD | Modifier::DIM),
                    ),
                    plain_rows(text, inner),
                    true,
                    false,
                ),
                Part::Assistant(text) => (
                    Span::styled("• ", theme.dim),
                    markdown_rows(text, inner, theme),
                    false,
                    false,
                ),
                Part::Call { name, arguments } => (
                    Span::styled("◦ ", theme.dim),
                    vec![Line::from(tools::summary(&finished_tool_call(
                        name, arguments,
                    )))],
                    false,
                    true,
                ),
                Part::Output(text) | Part::Compaction(text) | Part::Notice(text) => {
                    (Span::raw("  "), plain_rows(text, inner), false, true)
                }
            };
            for (index, line) in rows.into_iter().enumerate() {
                let mut spans = vec![if index == 0 {
                    marker.clone()
                } else {
                    Span::raw("  ")
                }];
                spans.extend(line.spans.into_iter().map(|span| {
                    if quiet {
                        Span::styled(span.content, theme.dim.patch(span.style))
                    } else {
                        span
                    }
                }));
                let line = wrap::fit(spans, width, true);
                lines.push(if user {
                    pad(line, width, theme.user())
                } else {
                    line
                });
            }
        }
        if lines.is_empty() {
            lines.push(wrap::fit(
                vec![Span::styled("No conversation messages yet.", theme.dim)],
                width,
                true,
            ));
        }
        lines
    }
}

#[derive(Default)]
struct Turn<'a> {
    user: Option<&'a str>,
    has_activity: bool,
}

impl Turn<'_> {
    fn is_empty(&self) -> bool {
        self.user.is_none() && !self.has_activity
    }
}

/// The conversation as turns, each opened by the user's message.
fn turns(parts: &[Part]) -> Vec<Turn<'_>> {
    let mut turns = Vec::new();
    let mut turn = Turn::default();
    for part in parts {
        match part {
            Part::User(text) => turns.push(std::mem::replace(
                &mut turn,
                Turn {
                    user: Some(text),
                    has_activity: false,
                },
            )),
            Part::Assistant(_) | Part::Call { .. } | Part::Compaction(_) | Part::Notice(_) => {
                turn.has_activity = true
            }
            Part::Output(_) => {}
        }
    }
    turns.push(turn);
    turns.retain(|turn| !turn.is_empty());
    turns
}

fn toolbar_group(
    label: &str,
    options: [(&'static str, Control); 2],
    active: bool,
    focused: bool,
    theme: &Theme,
    offset: usize,
) -> (Vec<Span<'static>>, [(Control, usize, usize); 2], usize) {
    let label_style = if focused {
        theme.accent.add_modifier(Modifier::BOLD)
    } else {
        theme.dim
    };
    let prefix = format!("{label} ");
    let mut col = offset + wrap::width(&prefix);
    let mut spans = vec![Span::styled(prefix, label_style)];
    let mut rects = [(options[0].1, 0, 0), (options[1].1, 0, 0)];
    for (index, (option, control)) in options.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
            col += 2;
        }
        let style = if (index == 1) == active {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            theme.dim
        };
        let width = wrap::width(option);
        rects[index] = (control, col, col + width);
        col += width;
        spans.push(Span::styled(option, style));
    }
    (spans, rects, col)
}

fn narrow_meta(
    folder: Option<&str>,
    folder_width: usize,
    date: &str,
    date_width: usize,
    tone: Style,
) -> Vec<Span<'static>> {
    let mut right = Vec::new();
    if let Some(folder) = folder {
        let cell = wrap::fit(
            vec![Span::styled(folder.to_owned(), tone)],
            folder_width,
            true,
        );
        let used = wrap::line_width(&cell);
        right.extend(cell.spans);
        right.push(Span::raw(" ".repeat(folder_width - used + 2)));
    }
    right.push(Span::styled(format!("{date:>date_width$}"), tone));
    right
}

fn session_meta_tags(session: &Summary) -> Vec<String> {
    let mut tags = Vec::new();
    if let Some(runtime) = session.external_runtime() {
        tags.push(format!("{runtime} · desktop only"));
    }
    if session.worktree {
        tags.push("worktree".into());
    }
    tags
}

fn session_badges(session: &Summary, selected: bool, theme: &Theme) -> Vec<Span<'static>> {
    let tone = if selected { theme.secondary } else { theme.dim };
    let mut spans = Vec::new();
    if let Some(runtime) = session.external_runtime() {
        spans.push(Span::styled(format!("[{runtime}] "), tone));
    }
    if session.worktree {
        spans.push(Span::styled("[worktree] ", tone));
    }
    spans
}

fn session_title(session: &Summary, selected: bool, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = vec![if selected {
        Span::styled("› ", theme.accent.add_modifier(Modifier::BOLD))
    } else {
        Span::raw("  ")
    }];
    spans.extend(session_badges(session, selected, theme));
    let style = match (session.external_runtime().is_some(), selected) {
        (true, true) => theme.dim.add_modifier(Modifier::BOLD),
        (true, false) => theme.dim,
        (false, true) => Style::default().add_modifier(Modifier::BOLD),
        (false, false) => Style::default(),
    };
    spans.push(Span::styled(title(session), style));
    spans
}

fn session_row(
    session: &Summary,
    right: Vec<Span<'static>>,
    width: usize,
    selected: bool,
    theme: &Theme,
) -> Line<'static> {
    let base = if selected {
        theme.selection()
    } else {
        Style::default()
    };
    if width < 5 {
        return pad(
            wrap::fit(session_title(session, selected, theme), width, true),
            width,
            base,
        );
    }
    let content_width = width - 4;
    let inner = sheet::split(
        session_title(session, selected, theme),
        right,
        content_width,
    );
    let fill = content_width.saturating_sub(wrap::line_width(&inner));
    let mut spans = vec![Span::raw(" "), Span::styled(" ", base)];
    for span in inner.spans {
        spans.push(Span::styled(span.content, base.patch(span.style)));
    }
    spans.push(Span::styled(" ".repeat(fill + 1), base));
    spans.push(Span::raw(" "));
    Line::from(spans)
}

#[derive(Default)]
struct DigestBudget {
    prompt_header: bool,
    prompts: usize,
    gap: bool,
    reply_header: bool,
    reply: usize,
}

fn single_section_budget(count: usize, room: usize) -> (bool, usize) {
    let header = count > 0 && room >= 2;
    (header, count.min(room - usize::from(header)))
}

fn digest_budget(prompts: usize, reply: usize, room: usize) -> DigestBudget {
    if prompts == 0 {
        let (reply_header, reply) = single_section_budget(reply, room);
        return DigestBudget {
            reply_header,
            reply,
            ..DigestBudget::default()
        };
    }
    if reply == 0 {
        let (prompt_header, prompts) = single_section_budget(prompts, room);
        return DigestBudget {
            prompt_header,
            prompts,
            ..DigestBudget::default()
        };
    }
    if room < 4 {
        return DigestBudget {
            prompts: usize::from(room > 0),
            gap: room == 3,
            reply: reply.min(usize::from(room >= 2)),
            ..DigestBudget::default()
        };
    }
    if prompts + reply + 2 <= room {
        return DigestBudget {
            prompt_header: true,
            prompts,
            gap: prompts + reply + 3 <= room,
            reply_header: true,
            reply,
        };
    }
    let gap = room >= 6;
    let avail = room - 2 - usize::from(gap);
    let max_reply = avail.saturating_sub(prompts.min(2)).max(1);
    let reply_rows = reply.min(max_reply);
    let prompt_rows = prompts.min(avail.saturating_sub(reply_rows));
    DigestBudget {
        prompt_header: true,
        prompts: prompt_rows,
        gap,
        reply_header: true,
        reply: reply_rows,
    }
}

fn section_label(label: &'static str, width: usize, theme: &Theme) -> Line<'static> {
    wrap::fit(
        vec![Span::styled(label, theme.dim.add_modifier(Modifier::BOLD))],
        width,
        true,
    )
}

fn prompt_line(index: usize, text: &str, width: usize, theme: &Theme) -> Line<'static> {
    wrap::fit(
        vec![
            Span::styled("│ ", theme.separator),
            Span::styled(format!("{}. ", index + 1), theme.dim),
            Span::raw(text.to_owned()),
        ],
        width,
        true,
    )
}

fn outline_lines(
    prompts: &[String],
    budget: usize,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if budget == 0 || prompts.is_empty() {
        return Vec::new();
    }
    if prompts.len() <= budget {
        return prompts
            .iter()
            .enumerate()
            .map(|(index, text)| prompt_line(index, text, width, theme))
            .collect();
    }
    if budget == 1 {
        return vec![prompt_line(0, &prompts[0], width, theme)];
    }
    let tail = budget - 2;
    let skipped = prompts.len() - 1 - tail;
    let mut lines = vec![prompt_line(0, &prompts[0], width, theme)];
    lines.push(wrap::fit(
        vec![
            Span::styled("│ ", theme.separator),
            Span::styled(
                format!("… {skipped} more {}", plural(skipped, "prompt")),
                theme.dim.add_modifier(Modifier::ITALIC),
            ),
        ],
        width,
        true,
    ));
    let start = prompts.len() - tail;
    for (offset, text) in prompts[start..].iter().enumerate() {
        lines.push(prompt_line(start + offset, text, width, theme));
    }
    lines
}

fn latest_reply(parts: &[Part], width: usize, theme: &Theme) -> Vec<Line<'static>> {
    parts
        .iter()
        .rev()
        .find_map(|part| match part {
            Part::Assistant(text) => {
                let lines = reply_summary_lines(text, width, theme);
                (!lines.is_empty()).then_some(lines)
            }
            _ => None,
        })
        .unwrap_or_default()
}

struct ActivityTally {
    verb: &'static str,
    noun: Option<&'static str>,
    count: usize,
}

fn tally_activity(parts: &[Part]) -> (Vec<ActivityTally>, bool) {
    let mut counts: Vec<ActivityTally> = Vec::new();
    let mut compacted = false;
    for part in parts {
        match part {
            Part::Call { name, arguments } => {
                let (verb, noun) = tools::tally(&finished_tool_call(name, arguments));
                match counts
                    .iter_mut()
                    .find(|entry| entry.verb == verb && entry.noun == noun)
                {
                    Some(entry) => entry.count += 1,
                    None => counts.push(ActivityTally {
                        verb,
                        noun,
                        count: 1,
                    }),
                }
            }
            Part::Compaction(_) => compacted = true,
            _ => {}
        }
    }
    (counts, compacted)
}

fn activity_summary(parts: &[Part], width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let (counts, compacted) = tally_activity(parts);
    let mut items: Vec<String> = counts
        .into_iter()
        .map(|entry| match entry.noun {
            Some(noun) => format!(
                "{} {} {}",
                entry.verb,
                entry.count,
                plural(entry.count, noun)
            ),
            None => entry.verb.to_owned(),
        })
        .collect();
    if compacted {
        items.push("Context compacted".into());
    }
    if items.is_empty() {
        return Vec::new();
    }
    vec![wrap::fit(
        vec![
            Span::styled("◦ ", theme.dim),
            Span::styled(items.join(" · "), theme.dim),
        ],
        width,
        true,
    )]
}

fn reply_summary_lines(reply: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let indent = [Span::raw("  ")];
    for paragraph in markdown_plain(reply) {
        let first = if lines.is_empty() {
            [Span::styled("• ", theme.dim)]
        } else {
            [Span::raw("  ")]
        };
        lines.extend(wrap::wrap(
            &[Span::styled(paragraph, theme.secondary)],
            width,
            &first,
            &indent,
        ));
        if lines.len() > REPLY_LINES {
            break;
        }
    }
    clip(lines, REPLY_LINES, width)
}

fn starts_summary_block(tag: &pulldown_cmark::Tag<'_>) -> bool {
    matches!(
        tag,
        pulldown_cmark::Tag::Paragraph
            | pulldown_cmark::Tag::Heading { .. }
            | pulldown_cmark::Tag::List(_)
            | pulldown_cmark::Tag::CodeBlock(_)
            | pulldown_cmark::Tag::BlockQuote(_)
            | pulldown_cmark::Tag::Table(_)
    )
}

fn ends_summary_line(end: pulldown_cmark::TagEnd) -> bool {
    matches!(
        end,
        pulldown_cmark::TagEnd::Paragraph
            | pulldown_cmark::TagEnd::Heading(_)
            | pulldown_cmark::TagEnd::Item
            | pulldown_cmark::TagEnd::CodeBlock
            | pulldown_cmark::TagEnd::TableHead
            | pulldown_cmark::TagEnd::TableRow
    )
}

fn flushes_summary_line(event: &pulldown_cmark::Event<'_>) -> bool {
    match event {
        pulldown_cmark::Event::HardBreak => true,
        pulldown_cmark::Event::Start(tag) => starts_summary_block(tag),
        pulldown_cmark::Event::End(end) => ends_summary_line(*end),
        _ => false,
    }
}

fn push_summary_line(lines: &mut Vec<String>, current: &mut String) {
    let trimmed = current.split_whitespace().collect::<Vec<_>>().join(" ");
    if !trimmed.is_empty() {
        lines.push(trimmed);
    }
    current.clear();
}

fn append_summary_text(lines: &mut Vec<String>, current: &mut String, text: &str) {
    for (index, segment) in text.split('\n').enumerate() {
        if index > 0 {
            push_summary_line(lines, current);
        }
        current.push_str(segment);
    }
}

fn markdown_plain(text: &str) -> Vec<String> {
    use pulldown_cmark::{Event, Options, Parser, TagEnd};
    let source = plain(text);
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let mut lines = Vec::new();
    let mut current = String::new();
    for event in Parser::new_ext(&source, options) {
        match event {
            Event::Text(part) | Event::Code(part) => {
                append_summary_text(&mut lines, &mut current, &part);
            }
            Event::SoftBreak | Event::End(TagEnd::TableCell) => current.push(' '),
            other if flushes_summary_line(&other) => {
                push_summary_line(&mut lines, &mut current);
            }
            _ => {}
        }
    }
    push_summary_line(&mut lines, &mut current);
    lines
}

fn append_transcript_hint(
    lines: &mut Vec<Line<'static>>,
    width: usize,
    rows: usize,
    theme: &Theme,
) {
    if !lines.is_empty() && lines.len() + 2 <= rows {
        lines.push(Line::default());
    }
    lines.push(wrap::fit(
        vec![
            Span::styled("ctrl+t", theme.secondary),
            Span::styled(" to view full conversation", theme.dim),
        ],
        width,
        true,
    ));
}

fn compose_digest(
    prompts: &[String],
    reply: &[Line<'static>],
    width: usize,
    rows: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let content_room = rows.saturating_sub(1).max(1);
    let budget = digest_budget(prompts.len(), reply.len(), content_room);
    let mut lines = Vec::new();
    if budget.prompt_header {
        lines.push(section_label("PROMPTS", width, theme));
    }
    lines.extend(outline_lines(prompts, budget.prompts, width, theme));
    if budget.gap {
        lines.push(Line::default());
    }
    if budget.reply_header {
        lines.push(section_label("LAST REPLY", width, theme));
    }
    if budget.reply > 0 {
        lines.extend(clip(reply.to_vec(), budget.reply, width));
    }
    if rows >= 2 || lines.is_empty() {
        append_transcript_hint(&mut lines, width, rows, theme);
    }
    lines
}

fn finished_tool_call(name: &str, arguments: &Value) -> Tool {
    let mut tool = Tool::new(String::new(), name.to_owned(), arguments.clone());
    tool.output = Some(Value::Null);
    tool
}

/// At most `rows` lines, the last one ending in `…` when more were cut.
fn clip(mut lines: Vec<Line<'static>>, rows: usize, width: usize) -> Vec<Line<'static>> {
    if lines.len() > rows {
        lines.truncate(rows);
        if let Some(last) = lines.pop() {
            let mut spans = last.spans;
            let style = spans.last().map_or_else(Style::default, |span| span.style);
            spans.push(Span::styled("…", style));
            lines.push(wrap::fit(spans, width, true));
        }
    }
    lines
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        noun.to_owned()
    } else {
        format!("{noun}s")
    }
}

fn pad(mut line: Line<'static>, width: usize, base: Style) -> Line<'static> {
    let used = wrap::line_width(&line);
    line.spans
        .push(Span::raw(" ".repeat(width.saturating_sub(used))));
    for span in &mut line.spans {
        span.style = base.patch(span.style);
    }
    line
}

fn markdown_rows(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = markdown::render(&plain(text), width, theme);
    while lines.last().is_some_and(|line| wrap::line_width(line) == 0) {
        lines.pop();
    }
    lines
}

fn plain_rows(text: &str, width: usize) -> Vec<Line<'static>> {
    plain(text)
        .split('\n')
        .flat_map(|line| wrap::wrap(&[Span::raw(line.to_owned())], width, &[], &[]))
        .collect()
}

/// Every word of the query in the session's text; most recent first, then by path.
fn matches(sessions: &[Summary], query: &str, created: bool) -> Vec<usize> {
    let words: Vec<String> = single_line(query)
        .to_lowercase()
        .split(' ')
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect();
    let mut found: Vec<usize> = (0..sessions.len())
        .filter(|index| {
            let session = &sessions[*index];
            let text = format!(
                "{} {} {} {} {} {}",
                session.first_message,
                session.cwd.display(),
                session.id,
                session.text,
                session.external_runtime().unwrap_or_default(),
                if session.worktree { "worktree" } else { "" },
            )
            .to_lowercase();
            words.iter().all(|word| text.contains(word.as_str()))
        })
        .collect();
    let time = |session: &Summary| {
        if created {
            session.created_at
        } else {
            session.modified
        }
    };
    found.sort_by(|a, b| {
        let (a, b) = (&sessions[*a], &sessions[*b]);
        time(b).cmp(&time(a)).then_with(|| a.path.cmp(&b.path))
    });
    found
}

fn single_line(text: &str) -> String {
    plain(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn title(session: &Summary) -> String {
    let title = single_line(&session.first_message);
    if title.is_empty() {
        single_line(&session.id)
    } else {
        title
    }
}

/// `key label` segments: the key at full strength, its label dim.
pub(crate) fn hint_line(text: &str, width: usize, theme: &Theme) -> Line<'static> {
    let light = theme.palette.light();
    let (key, label) = if light {
        (
            Style::default().fg(Color::Indexed(0)),
            Style::default().fg(Color::Indexed(8)),
        )
    } else {
        (
            Style::default(),
            Style::default().add_modifier(Modifier::DIM),
        )
    };
    let mut spans = Vec::new();
    for (index, segment) in text.split(" · ").enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", label));
        }
        let (name, rest) = segment
            .find(' ')
            .map_or((segment, ""), |at| segment.split_at(at));
        spans.push(Span::styled(name.to_owned(), key));
        spans.push(Span::styled(rest.to_owned(), label));
    }
    wrap::fit(spans, width, true)
}

/// `now`, minutes, hours or days ago, then `Oct 09` after 30 days, with the year when it
/// differs.
pub fn relative(time: u64, reference: u64) -> String {
    if time == 0 {
        return "unknown".into();
    }
    let minutes = reference.saturating_sub(time) / 60_000;
    match minutes {
        0 => "now".into(),
        1..60 => format!("{minutes}m ago"),
        60..1440 => format!("{}h ago", minutes / 60),
        1440..43200 => format!("{}d ago", minutes / 1440),
        _ => {
            let (year, month, day) = civil(time);
            if year == civil(reference).0 {
                const MONTHS: [&str; 12] = [
                    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov",
                    "Dec",
                ];
                format!("{} {day:02}", MONTHS[month as usize - 1])
            } else {
                format!("{year:04}-{month:02}-{day:02}")
            }
        }
    }
}

/// The UTC calendar date of a Unix millisecond time.
fn civil(time: u64) -> (i64, u32, u32) {
    let days = i64::try_from(time / 86_400_000).unwrap_or(0) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted + 2) / 5 + 1) as u32;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::ColorLevel;

    const REFERENCE: u64 = 1_800_000_000_000;

    fn test_theme() -> Theme {
        Theme::fixture(ColorLevel::TrueColor, false)
    }

    fn summary(id: &str, cwd: &str, title: &str, modified_min: u64, created_min: u64) -> Summary {
        Summary {
            path: PathBuf::from(format!("/sessions/{id}.jsonl")),
            id: id.into(),
            cwd: PathBuf::from(cwd),
            created_at: REFERENCE - created_min * 60_000,
            modified: REFERENCE - modified_min * 60_000,
            first_message: title.into(),
            text: title.into(),
            runtime: None,
            worktree: false,
        }
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    }

    fn picker_with(sessions: Vec<Summary>, preview: Option<(&str, Vec<Part>)>) -> Resume {
        let mut resume = Resume::new(1, false, PathBuf::from("/work/app"), None, REFERENCE);
        resume.loaded(Loaded::List {
            all: false,
            sessions: Ok(sessions),
        });
        if let Some((id, parts)) = preview {
            resume.loaded(Loaded::Preview {
                path: PathBuf::from(format!("/sessions/{id}.jsonl")),
                parts: Ok(parts),
            });
        }
        resume
    }

    #[test]
    fn dates_are_relative_then_absolute() {
        let ago = |minutes: u64| relative(REFERENCE - minutes * 60_000, REFERENCE);
        assert_eq!(
            [ago(0), ago(5), ago(125), ago(3 * 1440), ago(31 * 1440)],
            ["now", "5m ago", "2h ago", "3d ago", "2026-12-15"]
        );
        assert_eq!(relative(0, REFERENCE), "unknown");
        assert_eq!(civil(951_782_400_000), (2000, 2, 29));
    }

    #[test]
    fn empty_search_shows_dim_placeholder_without_reversed_cursor() {
        let theme = test_theme();
        let mut resume = picker_with(vec![summary("a1", "/work/app", "fix login", 5, 60)], None);
        let lines = resume.render(114, 20, &theme);
        let search_row = &lines[1];
        assert!(
            line_text(search_row).starts_with("  Search  type to filter…"),
            "{}",
            line_text(search_row)
        );
        assert!(
            !search_row
                .spans
                .iter()
                .any(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "empty search placeholder must not reverse-highlight any character: {search_row:?}"
        );
        assert!(
            search_row
                .spans
                .iter()
                .any(|span| span.content.contains("type to filter…")
                    && span.style.fg == theme.dim.fg),
            "placeholder should use dim tone: {search_row:?}"
        );

        resume.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        let lines = resume.render(114, 20, &theme);
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "non-empty search should render the cursor: {:?}",
            lines[1]
        );
    }

    #[test]
    fn toolbar_omits_radio_bullets_and_styles_active_and_focused_groups() {
        let theme = test_theme();
        let mut resume = picker_with(vec![summary("a1", "/work/app", "fix login", 5, 60)], None);
        let lines = resume.render(114, 30, &theme);
        let row = &lines[1];
        let text = line_text(row);
        assert!(!text.contains('●') && !text.contains('○'), "{text}");
        assert!(
            text.trim_end()
                .ends_with("Scope This folder  All    Sort Updated  Created"),
            "{text}"
        );
        assert_eq!(wrap::width(text.trim_end()), 112, "2-cell right margin");

        let style_of = |row: &Line<'_>, needle: &str| {
            row.spans
                .iter()
                .find(|span| span.content.as_ref() == needle)
                .unwrap_or_else(|| panic!("missing span {needle:?} in {row:?}"))
                .style
        };
        assert_eq!(
            style_of(row, "Scope "),
            theme.accent.add_modifier(Modifier::BOLD)
        );
        assert_eq!(style_of(row, "Sort "), theme.dim);
        assert!(
            style_of(row, "This folder")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(style_of(row, "All"), theme.dim);
        assert!(
            style_of(row, "Updated")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(style_of(row, "Created"), theme.dim);

        resume.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        resume.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        let lines = resume.render(114, 30, &theme);
        let row = &lines[1];
        assert_eq!(style_of(row, "Scope "), theme.dim);
        assert_eq!(
            style_of(row, "Sort "),
            theme.accent.add_modifier(Modifier::BOLD)
        );
        assert_eq!(style_of(row, "Updated"), theme.dim);
        assert!(
            style_of(row, "Created")
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn detail_metadata_deduplicates_folder_and_identical_timestamps() {
        let theme = test_theme();
        let right_of = |lines: &[Line<'_>]| -> Vec<String> {
            lines
                .iter()
                .filter_map(|line| {
                    let full = line_text(line);
                    full.split_once('│')
                        .map(|(_, right)| right.trim().to_owned())
                })
                .collect()
        };

        let mut same_time = picker_with(
            vec![summary("a1", "/work/app", "quick task", 5, 5)],
            Some(("a1", vec![Part::User("quick task".into())])),
        );
        let right = right_of(&same_time.render(114, 20, &theme));
        assert_eq!(right[1], "1 turn · updated 5m ago", "{right:#?}");
        assert!(!right[1].contains("/work/app"));
        assert!(!right[1].contains("created"));

        let mut diff_time = picker_with(
            vec![summary("a1", "/work/app", "long task", 5, 3 * 1440)],
            Some(("a1", vec![Part::User("long task".into())])),
        );
        let right = right_of(&diff_time.render(114, 20, &theme));
        assert_eq!(
            right[1], "1 turn · updated 5m ago · created 3d ago",
            "{right:#?}"
        );
        assert!(!right[1].contains("/work/app"));

        let mut all_same = picker_with(vec![summary("a1", "/work/app", "old task", 10, 60)], None);
        all_same.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        all_same.loaded(Loaded::List {
            all: true,
            sessions: Ok(vec![summary("b2", "/elsewhere/site", "fresh task", 1, 1)]),
        });
        let right = right_of(&all_same.render(114, 20, &theme));
        assert_eq!(right[1], "/elsewhere/site · updated 1m ago", "{right:#?}");
        assert!(!right[1].contains("created"));
    }

    #[test]
    fn detail_renders_numbered_prompt_outline_and_four_line_plain_reply_summary() {
        let theme = test_theme();
        let long_reply = "\
## Summary\n\n\
Done: **validated** the `email` field across login and signup flows.\n\n\
Added unit tests covering empty passwords, malformed addresses, and unicode local parts.\n\n\
Updated error banners in the form component so users see field-level hints immediately.\n\n\
Verified all integration suites pass without regressions across wide and narrow viewports.\n\n\
Extra trailing paragraph that must be clipped out of the four-line summary.";
        let parts = vec![
            Part::User("first prompt about login validation and a very long explanation that should truncate cleanly on one line".into()),
            Part::Assistant("earlier reply that should not be shown".into()),
            Part::User("second prompt asking for regression tests".into()),
            Part::Assistant(long_reply.into()),
        ];
        let mut resume = picker_with(
            vec![summary("a1", "/work/app", "fix login", 5, 120)],
            Some(("a1", parts)),
        );
        let lines = resume.render(114, 24, &theme);
        let right: Vec<String> = lines
            .iter()
            .filter_map(|line| {
                let full = line_text(line);
                full.split_once('│')
                    .map(|(_, right)| right.trim().to_owned())
            })
            .collect();

        assert!(
            right[2].starts_with("───"),
            "divider below meta: {right:#?}"
        );
        assert!(right[3].is_empty(), "blank line below divider: {right:#?}");
        assert_eq!(right[4], "PROMPTS", "{right:#?}");
        assert!(right[5].starts_with("│ 1. first prompt"), "{right:#?}");
        assert!(
            right[5].ends_with('…'),
            "long prompt truncates to 1 line: {right:#?}"
        );
        assert_eq!(
            right[6], "│ 2. second prompt asking for regression tests",
            "{right:#?}"
        );
        assert!(right[7].is_empty(), "gap before latest reply: {right:#?}");
        assert_eq!(right[8], "LAST REPLY", "{right:#?}");

        let hint_index = right
            .iter()
            .position(|row| row.contains("ctrl+t"))
            .unwrap_or_else(|| panic!("missing ctrl+t hint in {right:#?}"));
        let reply_rows: Vec<&String> = right[9..hint_index]
            .iter()
            .filter(|row| !row.is_empty())
            .collect();
        assert_eq!(
            reply_rows.len(),
            4,
            "latest reply capped at 4 lines: {right:#?}"
        );
        let joined_reply = reply_rows
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !joined_reply.contains("**") && !joined_reply.contains("##"),
            "reply summary must be plain text: {joined_reply}"
        );
        assert!(
            !joined_reply.contains("earlier reply"),
            "must show latest reply only: {joined_reply}"
        );
        assert!(
            reply_rows.last().is_some_and(|row| row.ends_with('…')),
            "clipped reply ends with ellipsis: {reply_rows:#?}"
        );

        let mut many_parts = Vec::new();
        for n in 1..=12 {
            many_parts.push(Part::User(format!("turn {n} prompt")));
            many_parts.push(Part::Assistant(format!("reply {n}")));
        }
        let mut long_resume = picker_with(
            vec![summary("m1", "/work/app", "many turns", 2, 120)],
            Some(("m1", many_parts)),
        );
        let lines = long_resume.render(114, 16, &theme);
        assert_eq!(lines.len(), 16);
        let right: Vec<String> = lines
            .iter()
            .filter_map(|line| {
                let full = line_text(line);
                full.split_once('│')
                    .map(|(_, right)| right.trim().to_owned())
            })
            .collect();
        assert!(
            right.iter().any(|row| row.starts_with("│ 1. turn 1")),
            "{right:#?}"
        );
        assert!(
            right
                .iter()
                .any(|row| row.starts_with("│ … ") && row.contains("more prompt")),
            "{right:#?}"
        );
        assert!(
            right.iter().any(|row| row.contains("reply 12")),
            "{right:#?}"
        );
        assert!(right.iter().any(|row| row.contains("ctrl+t")), "{right:#?}");
    }

    #[test]
    fn markdown_plain_flushes_tight_nested_lists_and_code_blocks() {
        let md = "- parent\n  - child\n- run:\n  ```sh\n  echo hi\n  ```";
        assert_eq!(
            markdown_plain(md),
            vec!["parent", "child", "run:", "echo hi"]
        );
    }

    #[test]
    fn wide_layout_has_symmetrical_margins_42_58_split_and_single_line_rows() {
        let theme = test_theme();
        let mut resume = picker_with(
            vec![
                summary("a1", "/work/app", "fix login", 5, 120),
                summary("b2", "/work/app", "write release notes", 120, 240),
            ],
            Some((
                "a1",
                vec![
                    Part::User("fix login".into()),
                    Part::Assistant("Done.".into()),
                ],
            )),
        );
        let width = 114;
        let lines = resume.render(width, 20, &theme);
        assert_eq!(lines.len(), 20);

        assert_eq!(wrap::width(line_text(&lines[1]).trim_end()), width - 2);
        assert_eq!(wrap::width(line_text(&lines[19]).trim_end()), width - 2);

        let left_cols = width * 42 / 100;
        let first_session_line = &lines[3];
        let first_text = line_text(first_session_line);
        let (left_part, right_part) = first_text.split_once('│').expect("wide split divider");
        assert_eq!(wrap::width(left_part), left_cols);
        assert!(left_part.starts_with("  › fix login"));
        assert!(
            left_part.ends_with("5m ago  "),
            "2 spaces before │: {left_part:?}"
        );
        assert!(
            right_part.starts_with("  fix login"),
            "2 spaces after │: {right_part:?}"
        );

        let second_text = line_text(&lines[4]);
        let (second_left, _) = second_text.split_once('│').expect("second row divider");
        assert!(second_left.starts_with("    write release notes"));
        assert!(second_left.ends_with("2h ago  "), "{second_left:?}");

        let divider_row = line_text(&lines[5]);
        assert_eq!(
            wrap::width(divider_row.trim_end()),
            width - 2,
            "right pane rule keeps 2-cell right margin: {divider_row:?}"
        );

        let selected_bg = theme.selection().bg;
        let mut col = 0;
        let mut highlighted = Vec::new();
        for span in &first_session_line.spans {
            let w = wrap::width(&span.content);
            if span.style.bg == selected_bg && selected_bg.is_some() {
                highlighted.push(col..col + w);
            }
            col += w;
        }
        assert_eq!(
            highlighted.first().map(|r| r.start),
            Some(1),
            "1-cell left outer margin before highlight: {highlighted:?}"
        );
        assert_eq!(
            highlighted.last().map(|r| r.end),
            Some(left_cols - 1),
            "1-cell right outer margin before │: {highlighted:?}"
        );
    }

    #[test]
    fn tool_only_session_falls_back_to_activity_summary_and_ctrl_t_opens_full_transcript() {
        let theme = test_theme();
        let parts = vec![
            Part::User("run tests".into()),
            Part::Call {
                name: "bash".into(),
                arguments: serde_json::json!({"command": "cargo test"}),
            },
            Part::Output("all passed".into()),
        ];
        let mut resume = picker_with(
            vec![summary("t1", "/work/app", "run tests", 3, 10)],
            Some(("t1", parts)),
        );
        let right: Vec<String> = resume
            .render(114, 18, &theme)
            .iter()
            .filter_map(|line| {
                line_text(line)
                    .split_once('│')
                    .map(|(_, r)| r.trim().to_owned())
            })
            .collect();
        assert!(
            right.iter().any(|row| row == "│ 1. run tests"),
            "{right:#?}"
        );
        assert!(right.iter().any(|row| row == "LAST REPLY"), "{right:#?}");
        assert!(
            right.iter().any(|row| row == "◦ Ran 1 command"),
            "tool-only fallback summary: {right:#?}"
        );
        assert!(right.iter().any(|row| row.contains("ctrl+t")), "{right:#?}");

        resume.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        let full: Vec<String> = resume
            .render(114, 18, &theme)
            .iter()
            .map(|line| line_text(line).trim_end().to_owned())
            .collect();
        assert!(
            full[0].starts_with("── Transcript · run tests "),
            "{full:#?}"
        );
        assert!(full.iter().any(|row| row == "› run tests"), "{full:#?}");
        assert!(
            full.iter().any(|row| row == "◦ Ran cargo test"),
            "{full:#?}"
        );
        assert!(full.iter().any(|row| row == "  all passed"), "{full:#?}");
        assert_eq!(
            wrap::width(full[17].trim_end()),
            112,
            "full hints 2-cell right margin"
        );
    }

    fn mouse(kind: MouseEventKind, column: usize, row: usize) -> MouseEvent {
        MouseEvent {
            kind,
            column: column as u16,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn span_col(line: &Line<'_>, needle: &str) -> (usize, usize) {
        let mut col = 0;
        for span in &line.spans {
            let width = wrap::width(&span.content);
            if span.content.as_ref() == needle {
                return (col, col + width);
            }
            col += width;
        }
        panic!("missing span {needle:?} in {line:?}");
    }

    #[test]
    fn wide_and_narrow_hit_coordinates_match_rendered_controls_and_rows() {
        let theme = test_theme();
        let mut resume = picker_with(
            vec![
                summary("a1", "/work/app", "fix login", 5, 120),
                summary("b2", "/work/app", "write release notes", 120, 240),
            ],
            None,
        );

        let wide = resume.render(114, 20, &theme);
        for (label, expected) in [
            ("This folder", Control::ThisFolder),
            ("All", Control::All),
            ("Updated", Control::Updated),
            ("Created", Control::Created),
        ] {
            let (start, end) = span_col(&wide[1], label);
            assert_eq!(
                resume.hit_at(1, start),
                Some(HitTarget::Control(expected)),
                "{label} start col {start}"
            );
            assert_eq!(
                resume.hit_at(1, end - 1),
                Some(HitTarget::Control(expected)),
                "{label} end-1 col {}",
                end - 1
            );
            assert_ne!(
                resume.hit_at(1, start - 1),
                Some(HitTarget::Control(expected)),
                "{label} before start"
            );
            assert_ne!(
                resume.hit_at(1, end),
                Some(HitTarget::Control(expected)),
                "{label} at end"
            );
        }

        let left_cols = 114 * 42 / 100;
        assert_eq!(
            resume.hit_at(3, 0),
            Some(HitTarget::Row("/sessions/a1.jsonl".into()))
        );
        assert_eq!(
            resume.hit_at(3, left_cols - 1),
            Some(HitTarget::Row("/sessions/a1.jsonl".into()))
        );
        assert_eq!(resume.hit_at(3, left_cols), None, "divider is not a row");
        assert_eq!(
            resume.hit_at(3, left_cols + 4),
            None,
            "right pane is not a row"
        );
        assert_eq!(
            resume.hit_at(4, 5),
            Some(HitTarget::Row("/sessions/b2.jsonl".into()))
        );
        assert_eq!(resume.hit_at(5, 5), None, "empty area below list");

        let narrow = resume.render(60, 20, &theme);
        for (label, expected) in [
            ("This folder", Control::ThisFolder),
            ("All", Control::All),
            ("Updated", Control::Updated),
            ("Created", Control::Created),
        ] {
            let (start, end) = span_col(&narrow[2], label);
            assert_eq!(
                resume.hit_at(2, start),
                Some(HitTarget::Control(expected)),
                "narrow {label} start"
            );
            assert_eq!(
                resume.hit_at(2, end - 1),
                Some(HitTarget::Control(expected)),
                "narrow {label} end-1"
            );
        }
        assert_eq!(
            resume.hit_at(4, 0),
            Some(HitTarget::Row("/sessions/a1.jsonl".into()))
        );
        assert_eq!(
            resume.hit_at(4, 59),
            Some(HitTarget::Row("/sessions/a1.jsonl".into()))
        );
        assert_eq!(
            resume.hit_at(5, 30),
            Some(HitTarget::Row("/sessions/b2.jsonl".into()))
        );
        assert_eq!(
            resume.hit_at(6, 5),
            None,
            "narrow preview area is not a row"
        );

        let truncated = resume.render(40, 14, &theme);
        assert!(line_text(&truncated[2]).contains("This folder"));
        assert!(line_text(&truncated[2]).contains("All"));
        assert!(!line_text(&truncated[2]).contains("Created"));
        for col in 0..40 {
            assert_ne!(
                resume.hit_at(2, col),
                Some(HitTarget::Control(Control::Created)),
                "truncated-away Created control must not have a hit box at col {col}"
            );
        }

        resume.loaded(Loaded::List {
            all: false,
            sessions: Err("disk error".into()),
        });
        let errored = resume.render(114, 20, &theme);
        let (all_start, _) = span_col(&errored[2], "All");
        assert_eq!(resume.hit_at(1, all_start), None);
        assert_eq!(
            resume.hit_at(2, all_start),
            Some(HitTarget::Control(Control::All))
        );
        assert_eq!(
            resume.hit_at(4, 4),
            Some(HitTarget::Row("/sessions/a1.jsonl".into()))
        );
    }

    #[test]
    fn single_click_selects_and_double_click_resumes_within_400ms() {
        let theme = test_theme();
        let t0 = Instant::now();
        let mut resume = picker_with(
            vec![
                summary("a1", "/work/app", "fix login", 5, 120),
                summary("b2", "/work/app", "write release notes", 120, 240),
            ],
            None,
        );
        resume.take_reads();
        resume.render(114, 20, &theme);

        assert_eq!(
            resume.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 4), t0),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(resume.selected, 1);
        assert_eq!(
            resume.take_reads(),
            vec![Read::Preview("/sessions/b2.jsonl".into())]
        );
        assert_eq!(
            resume.mouse(
                mouse(MouseEventKind::Drag(MouseButton::Left), 12, 4),
                t0 + Duration::from_millis(20)
            ),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(
            resume.mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), 12, 4),
                t0 + Duration::from_millis(30)
            ),
            MouseOutcome::Handled(Outcome::Open)
        );

        resume.loaded(Loaded::Preview {
            path: "/sessions/b2.jsonl".into(),
            parts: Ok(vec![Part::User("write release notes".into())]),
        });
        assert_eq!(
            resume.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 6, 4),
                t0 + Duration::from_millis(400)
            ),
            MouseOutcome::Handled(Outcome::Pick("/sessions/b2.jsonl".into()))
        );

        let mut slow = picker_with(
            vec![
                summary("a1", "/work/app", "fix login", 5, 120),
                summary("b2", "/work/app", "write release notes", 120, 240),
            ],
            None,
        );
        slow.render(114, 20, &theme);
        assert_eq!(
            slow.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 4), t0),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(
            slow.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 6, 4),
                t0 + Duration::from_millis(401)
            ),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(
            slow.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 6, 4),
                t0 + Duration::from_millis(600)
            ),
            MouseOutcome::Handled(Outcome::Pick("/sessions/b2.jsonl".into()))
        );

        let mut switched = picker_with(
            vec![
                summary("a1", "/work/app", "fix login", 5, 120),
                summary("b2", "/work/app", "write release notes", 120, 240),
            ],
            None,
        );
        switched.render(114, 20, &theme);
        assert_eq!(
            switched.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 3), t0),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(
            switched.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 6, 4),
                t0 + Duration::from_millis(100)
            ),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(switched.selected, 1);

        assert_eq!(
            switched.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 70, 4),
                t0 + Duration::from_millis(150)
            ),
            MouseOutcome::Pass
        );
        assert_eq!(
            switched.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 6, 4),
                t0 + Duration::from_millis(200)
            ),
            MouseOutcome::Handled(Outcome::Open),
            "clicking outside must clear pending double-click"
        );
    }

    #[test]
    fn clicking_scope_and_sort_controls_switches_mode_and_focus() {
        let theme = test_theme();
        let t0 = Instant::now();
        let mut resume = picker_with(
            vec![
                summary("a1", "/work/app", "fix login", 5, 3 * 1440),
                summary("b2", "/work/app", "write release notes", 120, 2),
            ],
            None,
        );
        resume.take_reads();
        let lines = resume.render(114, 20, &theme);
        let (this_col, _) = span_col(&lines[1], "This folder");
        let (all_col, _) = span_col(&lines[1], "All");
        let (updated_col, _) = span_col(&lines[1], "Updated");
        let (created_col, _) = span_col(&lines[1], "Created");

        resume.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 3), t0);
        assert_eq!(
            resume.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), created_col, 1),
                t0 + Duration::from_millis(50)
            ),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert!(resume.created);
        assert!(resume.sort_focused);
        assert_eq!(
            resume.list()[resume.filtered[0]].id,
            "b2",
            "newest created first"
        );
        assert_eq!(
            resume.current().map(|s| s.id.as_str()),
            Some("a1"),
            "selected session preserved across sort switch"
        );

        let after_sort = resume.render(114, 20, &theme);
        assert!(line_text(&after_sort[4]).contains("fix login"));
        assert_eq!(
            resume.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 6, 4),
                t0 + Duration::from_millis(120)
            ),
            MouseOutcome::Handled(Outcome::Open),
            "toolbar click must clear pending double-click"
        );

        resume.mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), updated_col, 1),
            t0 + Duration::from_millis(200),
        );
        assert!(!resume.created);
        assert!(resume.sort_focused);
        assert_eq!(resume.list()[resume.filtered[0]].id, "a1");

        resume.mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), all_col, 1),
            t0 + Duration::from_millis(250),
        );
        assert!(resume.all);
        assert!(!resume.sort_focused);
        assert_eq!(resume.take_reads(), vec![Read::List { all: true }]);

        resume.loaded(Loaded::List {
            all: true,
            sessions: Ok(vec![summary("c3", "/elsewhere/site", "tune build", 1, 1)]),
        });
        resume.render(114, 20, &theme);
        resume.mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), this_col, 1),
            t0 + Duration::from_millis(300),
        );
        assert!(!resume.all);
        assert!(!resume.sort_focused);
        assert_eq!(resume.list()[resume.filtered[0]].id, "a1");
    }

    #[test]
    fn wheel_moves_selection_in_list_and_scrolls_full_transcript() {
        let theme = test_theme();
        let t0 = Instant::now();
        let long_parts: Vec<Part> = (0..30)
            .map(|n| Part::User(format!("prompt line {n}")))
            .collect();
        let mut resume = picker_with(
            vec![
                summary("a1", "/work/app", "first", 1, 10),
                summary("b2", "/work/app", "second", 2, 20),
                summary("c3", "/work/app", "third", 3, 30),
            ],
            Some(("a1", long_parts)),
        );
        resume.take_reads();
        resume.render(114, 14, &theme);

        assert_eq!(
            resume.mouse(mouse(MouseEventKind::ScrollDown, 10, 5), t0),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(resume.selected, 1);
        assert_eq!(
            resume.take_reads(),
            vec![Read::Preview("/sessions/b2.jsonl".into())]
        );

        resume.mouse(mouse(MouseEventKind::ScrollDown, 10, 5), t0);
        assert_eq!(resume.selected, 2);
        resume.mouse(mouse(MouseEventKind::ScrollUp, 10, 5), t0);
        assert_eq!(resume.selected, 1);
        resume.mouse(mouse(MouseEventKind::ScrollUp, 10, 5), t0);
        assert_eq!(resume.selected, 0);

        resume.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        resume.render(114, 14, &theme);
        assert_eq!(resume.scroll, 0);
        assert_eq!(
            resume.mouse(mouse(MouseEventKind::ScrollDown, 10, 5), t0),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(resume.scroll, 3);
        resume.mouse(mouse(MouseEventKind::ScrollUp, 10, 5), t0);
        assert_eq!(resume.scroll, 0);
    }

    #[test]
    fn entering_ctrl_t_invalidates_hitboxes_before_and_after_render() {
        let theme = test_theme();
        let t0 = Instant::now();
        let mut resume = picker_with(
            vec![
                summary("a1", "/work/app", "fix login", 5, 120),
                summary("b2", "/work/app", "write release notes", 120, 240),
            ],
            Some(("a1", vec![Part::User("fix login".into())])),
        );
        let lines = resume.render(114, 20, &theme);
        let (all_col, _) = span_col(&lines[1], "All");
        resume.take_reads();

        resume.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(
            resume.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), all_col, 1),
                t0
            ),
            MouseOutcome::Pass,
            "old toolbar hitbox must be invalidated before next render"
        );
        assert_eq!(
            resume.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 4), t0),
            MouseOutcome::Pass,
            "old row hitbox must be invalidated before next render"
        );
        assert!(!resume.all);
        assert_eq!(resume.selected, 0);
        assert!(resume.take_reads().is_empty());

        resume.render(114, 20, &theme);
        assert_eq!(
            resume.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), all_col, 1),
                t0
            ),
            MouseOutcome::Pass,
            "toolbar hitbox must stay empty while in Ctrl+T"
        );
        assert_eq!(
            resume.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 4), t0),
            MouseOutcome::Pass,
            "row hitbox must stay empty while in Ctrl+T"
        );
        assert!(!resume.all);
        assert_eq!(resume.selected, 0);
    }

    #[test]
    fn summary_separates_gfm_table_head_from_first_row() {
        let table = "| Metric | Value |\n| --- | --- |\n| Latency | 12ms |\n| Errors | 0 |";
        assert_eq!(
            markdown_plain(table),
            vec!["Metric Value", "Latency 12ms", "Errors 0"]
        );
        let theme = test_theme();
        let lines: Vec<String> = reply_summary_lines(table, 60, &theme)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(
            lines,
            vec!["• Metric Value", "  Latency 12ms", "  Errors 0"]
        );
    }

    #[test]
    fn reply_summary_lines_clips_many_paragraphs_with_ellipsis() {
        let theme = test_theme();
        let reply = (0..64)
            .map(|i| format!("Paragraph {i} with summary text."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let lines = reply_summary_lines(&reply, 50, &theme);
        assert_eq!(lines.len(), REPLY_LINES);
        assert!(
            line_text(&lines[REPLY_LINES - 1]).ends_with('…'),
            "{:?}",
            lines.iter().map(line_text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn wheel_burst_in_one_frame_only_queues_final_preview_read() {
        let theme = test_theme();
        let t0 = Instant::now();
        let mut resume = picker_with(
            vec![
                summary("s0", "/work/app", "zero", 1, 10),
                summary("s1", "/work/app", "one", 2, 20),
                summary("s2", "/work/app", "two", 3, 30),
                summary("s3", "/work/app", "three", 4, 40),
                summary("s4", "/work/app", "four", 5, 50),
            ],
            Some(("s0", vec![Part::User("zero".into())])),
        );
        resume.take_reads();
        resume.render(114, 16, &theme);

        for _ in 0..4 {
            assert_eq!(
                resume.mouse(mouse(MouseEventKind::ScrollDown, 10, 5), t0),
                MouseOutcome::Handled(Outcome::Open)
            );
        }
        assert_eq!(resume.selected, 4);
        assert_eq!(
            resume.take_reads(),
            vec![Read::Preview("/sessions/s4.jsonl".into())]
        );

        for _ in 0..2 {
            assert_eq!(
                resume.mouse(mouse(MouseEventKind::ScrollUp, 10, 5), t0),
                MouseOutcome::Handled(Outcome::Open)
            );
        }
        assert_eq!(resume.selected, 2);
        assert_eq!(
            resume.take_reads(),
            vec![Read::Preview("/sessions/s2.jsonl".into())]
        );
    }

    #[test]
    fn extreme_narrow_sizes_and_cjk_emoji_render_and_click_without_overflow_or_panic() {
        let theme = test_theme();
        let t0 = Instant::now();
        let widths = [0, 1, 4, 10];
        let heights = [0, 1, 2, 3, 4, 5, 6, 12];

        let check_surface = |resume: &mut Resume, label: &str| {
            for width in widths {
                for rows in heights {
                    let lines = resume.render(width, rows, &theme);
                    assert!(
                        lines.len() <= rows,
                        "{label} ({width}x{rows}) returned {} lines",
                        lines.len()
                    );
                    for (idx, line) in lines.iter().enumerate() {
                        assert!(
                            wrap::line_width(line) <= width.max(1),
                            "{label} ({width}x{rows}) row {idx} overflowed: width={} text={:?}",
                            wrap::line_width(line),
                            line_text(line)
                        );
                    }
                    for row in 0..=rows.min(6) {
                        for col in 0..=width.max(1) {
                            let _ = resume.mouse(
                                mouse(MouseEventKind::Down(MouseButton::Left), col, row),
                                t0,
                            );
                            let _ = resume
                                .mouse(mouse(MouseEventKind::Up(MouseButton::Left), col, row), t0);
                        }
                    }
                }
            }
        };

        let mut loading = Resume::new(1, false, "/work/项目🚀".into(), None, REFERENCE);
        check_surface(&mut loading, "loading");

        let mut empty = picker_with(vec![], None);
        check_surface(&mut empty, "empty");

        let mut populated = picker_with(
            vec![
                summary("cjk1", "/work/中文目录🔥", "修复登录表单 🚀 界面", 5, 120),
                summary("cjk2", "/elsewhere/测试✨", "编写发布说明 👩‍💻", 30, 240),
            ],
            Some((
                "cjk1",
                vec![
                    Part::User("修复中文输入法 🚀 问题".into()),
                    Part::Assistant(
                        "已完成验证 ✅\n\n| 字段 | 状态 |\n| --- | --- |\n| 宽字符 | 通过 🎉 |"
                            .into(),
                    ),
                ],
            )),
        );
        populated.all = true;
        populated.loaded(Loaded::List {
            all: true,
            sessions: Ok(vec![
                summary("cjk1", "/work/中文目录🔥", "修复登录表单 🚀 界面", 5, 120),
                summary("cjk2", "/elsewhere/测试✨", "编写发布说明 👩‍💻", 30, 240),
            ]),
        });
        populated.error = Some("读取会话失败 ⚠️".into());
        check_surface(&mut populated, "populated");

        populated.paste("中文🚀");
        check_surface(&mut populated, "filtered");

        let mut full_loading = picker_with(
            vec![summary("cjk3", "/work/项目", "加载中测试 🚀", 1, 10)],
            None,
        );
        full_loading.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        check_surface(&mut full_loading, "full-loading");

        full_loading.loaded(Loaded::Preview {
            path: "/sessions/cjk3.jsonl".into(),
            parts: Ok(vec![]),
        });
        check_surface(&mut full_loading, "full-empty");

        full_loading.loaded(Loaded::Preview {
            path: "/sessions/cjk3.jsonl".into(),
            parts: Ok(vec![
                Part::User("中文提问 👩‍💻".into()),
                Part::Assistant("回复内容 🎉".into()),
            ]),
        });
        check_surface(&mut full_loading, "full-ready");
    }

    #[test]
    fn resume_badges_render_worktree_and_external_runtime_and_block_selection() {
        let theme = test_theme();
        let t0 = Instant::now();
        let mut wt = summary("w1", "/home/worktrees/app/wt-1", "ship fix", 2, 10);
        wt.worktree = true;
        let mut codex = summary("x1", "/work/app", "codex task", 1, 5);
        codex.runtime = Some("codex".into());
        let mut explicit_native = summary("n1", "/work/app", "native task", 4, 20);
        explicit_native.runtime = Some("chui".into());
        let mut resume = picker_with(
            vec![codex, wt, explicit_native],
            Some(("x1", vec![Part::User("codex task".into())])),
        );

        let lines = resume.render(114, 18, &theme);
        let row0 = line_text(&lines[3]);
        let row1 = line_text(&lines[4]);
        let row2 = line_text(&lines[5]);
        assert!(row0.starts_with("  › [codex] codex task"), "{row0:?}");
        assert!(row1.starts_with("    [worktree] ship fix"), "{row1:?}");
        assert!(row2.starts_with("    native task"), "{row2:?}");
        assert!(!row2.contains("[chui]"), "{row2:?}");
        assert!(
            lines[3]
                .spans
                .iter()
                .any(|span| span.content.contains("codex task") && span.style.fg == theme.dim.fg),
            "external session title should be dimmed: {:?}",
            lines[3]
        );
        let meta_row = line_text(&lines[4]);
        assert!(
            meta_row.contains("codex · desktop only"),
            "detail meta should note external runtime: {meta_row:?}"
        );

        assert_eq!(
            resume.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Open
        );
        let after_enter = resume.render(114, 18, &theme);
        let notice = line_text(&after_enter[1]);
        assert!(
            notice.contains("Cannot resume codex session in terminal")
                && notice.contains("desktop app"),
            "{notice:?}"
        );

        assert_eq!(
            resume.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 4), t0),
            MouseOutcome::Handled(Outcome::Open)
        );
        assert_eq!(
            resume.mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 6, 4),
                t0 + Duration::from_millis(100)
            ),
            MouseOutcome::Handled(Outcome::Open),
            "double-clicking an external session must not pick it"
        );
        assert!(
            resume
                .error
                .as_deref()
                .is_some_and(|e| e.contains("codex") && e.contains("desktop app")),
            "{:?}",
            resume.error
        );

        resume.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(
            resume.full_view(),
            "read-only transcript stays available for external sessions"
        );
        resume.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        resume.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            resume.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Pick("/sessions/w1.jsonl".into())
        );

        resume.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            resume.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Pick("/sessions/n1.jsonl".into())
        );

        resume.paste("worktree");
        assert_eq!(resume.filtered.len(), 1);
        assert_eq!(resume.current().map(|s| s.id.as_str()), Some("w1"));
    }

    #[test]
    fn detail_renders_four_sections_with_prompts_bar_and_last_reply() {
        let theme = test_theme();
        let mut resume = picker_with(
            vec![summary("a1", "/work/app", "fix login", 5, 120)],
            Some((
                "a1",
                vec![
                    Part::User("fix login".into()),
                    Part::Assistant("Checked validation.".into()),
                    Part::User("add tests".into()),
                    Part::Assistant("Added regression tests.".into()),
                ],
            )),
        );
        let lines = resume.render(114, 20, &theme);
        let right: Vec<String> = lines
            .iter()
            .filter_map(|line| {
                line_text(line)
                    .split_once('│')
                    .map(|(_, right)| right.trim().to_owned())
            })
            .collect();

        assert_eq!(right[0], "fix login", "{right:#?}");
        assert_eq!(
            right[1], "2 turns · updated 5m ago · created 2h ago",
            "{right:#?}"
        );
        assert_eq!(right[4], "PROMPTS", "{right:#?}");
        assert_eq!(right[5], "│ 1. fix login", "{right:#?}");
        assert_eq!(right[6], "│ 2. add tests", "{right:#?}");
        assert!(right[7].is_empty(), "{right:#?}");
        assert_eq!(right[8], "LAST REPLY", "{right:#?}");
        assert_eq!(right[9], "• Added regression tests.", "{right:#?}");

        let prompt_line = &lines[8];
        let bar_span = prompt_line
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "│ ")
            .unwrap_or_else(|| panic!("missing prompt bar span in {prompt_line:?}"));
        assert_eq!(bar_span.style, theme.separator);
    }
}
