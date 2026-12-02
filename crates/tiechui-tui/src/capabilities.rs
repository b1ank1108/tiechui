//! Centralized terminal identity, multiplexer, color, clipboard, and input capabilities.

use crate::palette::ColorLevel;

const GHOSTTY_TERM: &str = "xterm-ghostty";

/// Known terminal emulator categories inferred from environment metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalName {
    AppleTerminal,
    Ghostty,
    Iterm2,
    WarpTerminal,
    VsCode,
    WezTerm,
    Kitty,
    Alacritty,
    Konsole,
    GnomeTerminal,
    Vte,
    WindowsTerminal,
    JetBrains,
    Zed,
    Herdr,
    Dumb,
    Unknown,
}

/// Active terminal multiplexer inferred from environment metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Multiplexer {
    Tmux,
    Screen,
    Zellij,
}

/// Framing used to deliver OSC 52 clipboard requests to the attached terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Osc52Target {
    /// Emit plain OSC 52 directly to stdout.
    Direct,
    /// Emit plain OSC 52 followed by a tmux DCS passthrough sequence.
    Tmux,
    /// Wrap BEL-terminated OSC 52 in bounded GNU screen DCS passthrough chunks.
    Screen,
}

/// Preferred clipboard delivery policy for the active terminal session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMode {
    /// Local session where native clipboard and terminal belong to the same host.
    FallbackOsc52,
    /// Remote SSH session where clipboard writes should target the attached terminal.
    Osc52,
    /// VS Code devcontainer (`REMOTE_CONTAINERS=true`) where native clipboards may be
    /// container-private, so terminal OSC 52 is preferred.
    PreferOsc52,
}

/// Snapshot of terminal capabilities derived from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalCapabilities {
    terminal: TerminalName,
    multiplexer: Option<Multiplexer>,
    is_ssh: bool,
    is_vscode_dev_container: bool,
    color_level: ColorLevel,
    osc52_target: Osc52Target,
    clipboard_mode: ClipboardMode,
    reflow_cap: usize,
    queue_hint: &'static str,
}

impl TerminalCapabilities {
    /// Detects capabilities from the current process environment.
    pub fn detect() -> Self {
        Self::from_env_with(&|key| std::env::var(key).ok())
    }

    /// Detects capabilities using an injectable environment lookup.
    pub fn from_env_with(env: &dyn Fn(&str) -> Option<String>) -> Self {
        let env = Env(env);
        let multiplexer = detect_multiplexer(&env);
        let terminal = detect_terminal(&env);
        let is_ssh = env.has_non_empty("SSH_TTY") || env.has_non_empty("SSH_CONNECTION");
        let is_vscode_dev_container = terminal == TerminalName::VsCode
            && env.var("REMOTE_CONTAINERS").as_deref() == Some("true");
        let color_level = detect_color_level(&env, terminal, multiplexer);
        let osc52_target = match multiplexer {
            Some(Multiplexer::Tmux) => Osc52Target::Tmux,
            Some(Multiplexer::Screen) => Osc52Target::Screen,
            Some(Multiplexer::Zellij) | None => Osc52Target::Direct,
        };
        let clipboard_mode = if is_vscode_dev_container {
            ClipboardMode::PreferOsc52
        } else if is_ssh {
            ClipboardMode::Osc52
        } else {
            ClipboardMode::FallbackOsc52
        };
        let reflow_cap = detect_reflow_cap(&env, terminal);
        let queue_hint = detect_queue_hint(terminal, multiplexer);
        Self {
            terminal,
            multiplexer,
            is_ssh,
            is_vscode_dev_container,
            color_level,
            osc52_target,
            clipboard_mode,
            reflow_cap,
            queue_hint,
        }
    }

    pub fn terminal(&self) -> TerminalName {
        self.terminal
    }

    pub fn multiplexer(&self) -> Option<Multiplexer> {
        self.multiplexer
    }

    pub fn is_ssh(&self) -> bool {
        self.is_ssh
    }

    pub fn is_vscode_dev_container(&self) -> bool {
        self.is_vscode_dev_container
    }

    pub fn color_level(&self) -> ColorLevel {
        self.color_level
    }

    pub fn osc52_target(&self) -> Osc52Target {
        self.osc52_target
    }

    pub fn clipboard_mode(&self) -> ClipboardMode {
        self.clipboard_mode
    }

    pub fn prefers_osc52(&self) -> bool {
        matches!(
            self.clipboard_mode,
            ClipboardMode::Osc52 | ClipboardMode::PreferOsc52
        )
    }

    pub fn reflow_cap(&self) -> usize {
        self.reflow_cap
    }

    pub fn queue_hint(&self) -> &'static str {
        self.queue_hint
    }
}

struct Env<'a>(&'a dyn Fn(&str) -> Option<String>);

impl Env<'_> {
    fn var(&self, key: &str) -> Option<String> {
        (self.0)(key)
    }

    fn has_var(&self, key: &str) -> bool {
        self.var(key).is_some()
    }

    fn non_empty(&self, key: &str) -> Option<String> {
        self.var(key).filter(|value| !value.trim().is_empty())
    }

    fn has_non_empty(&self, key: &str) -> bool {
        self.non_empty(key).is_some()
    }

    fn lower(&self, key: &str) -> String {
        self.var(key).unwrap_or_default().to_ascii_lowercase()
    }
}

fn detect_multiplexer(env: &Env<'_>) -> Option<Multiplexer> {
    if env.has_non_empty("TMUX") || env.has_non_empty("TMUX_PANE") {
        return Some(Multiplexer::Tmux);
    }
    if env.has_non_empty("STY") {
        return Some(Multiplexer::Screen);
    }
    if ["ZELLIJ", "ZELLIJ_SESSION_NAME", "ZELLIJ_VERSION"]
        .iter()
        .any(|key| env.has_non_empty(key))
    {
        return Some(Multiplexer::Zellij);
    }
    multiplexer_from_term(&env.lower("TERM"))
}

fn multiplexer_from_term(term: &str) -> Option<Multiplexer> {
    if term.starts_with("tmux") {
        Some(Multiplexer::Tmux)
    } else if term.starts_with("screen") {
        Some(Multiplexer::Screen)
    } else {
        None
    }
}

fn detect_terminal(env: &Env<'_>) -> TerminalName {
    if let Some(program) = env.non_empty("TERM_PROGRAM")
        && !program.eq_ignore_ascii_case("tmux")
    {
        return terminal_from_term_program(&program);
    }
    if let Some(name) = terminal_from_markers(env) {
        return name;
    }
    terminal_from_term(&env.lower("TERM"))
}

fn terminal_from_term_program(value: &str) -> TerminalName {
    const PROGRAMS: &[(&str, TerminalName)] = &[
        ("appleterminal", TerminalName::AppleTerminal),
        ("ghostty", TerminalName::Ghostty),
        ("iterm", TerminalName::Iterm2),
        ("iterm2", TerminalName::Iterm2),
        ("itermapp", TerminalName::Iterm2),
        ("warp", TerminalName::WarpTerminal),
        ("warpterminal", TerminalName::WarpTerminal),
        ("vscode", TerminalName::VsCode),
        ("wezterm", TerminalName::WezTerm),
        ("kitty", TerminalName::Kitty),
        ("alacritty", TerminalName::Alacritty),
        ("konsole", TerminalName::Konsole),
        ("gnometerminal", TerminalName::GnomeTerminal),
        ("vte", TerminalName::Vte),
        ("windowsterminal", TerminalName::WindowsTerminal),
        ("jediterm", TerminalName::JetBrains),
        ("jetbrainsjediterm", TerminalName::JetBrains),
        ("zed", TerminalName::Zed),
        ("herdr", TerminalName::Herdr),
        ("dumb", TerminalName::Dumb),
    ];
    let normalized: String = value
        .trim()
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_' | '.'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    PROGRAMS
        .iter()
        .find_map(|(key, name)| (*key == normalized).then_some(*name))
        .unwrap_or(TerminalName::Unknown)
}

fn terminal_from_markers(env: &Env<'_>) -> Option<TerminalName> {
    const MARKERS: &[(&str, TerminalName)] = &[
        ("VSCODE_INJECTION", TerminalName::VsCode),
        ("GHOSTTY_RESOURCES_DIR", TerminalName::Ghostty),
        ("WEZTERM_PANE", TerminalName::WezTerm),
        ("WEZTERM_VERSION", TerminalName::WezTerm),
        ("KITTY_WINDOW_ID", TerminalName::Kitty),
        ("ITERM_SESSION_ID", TerminalName::Iterm2),
        ("ITERM_PROFILE", TerminalName::Iterm2),
        ("ITERM_PROFILE_NAME", TerminalName::Iterm2),
        ("WARP_SESSION_ID", TerminalName::WarpTerminal),
        ("WARP_TERMINAL_SESSION_UUID", TerminalName::WarpTerminal),
        ("ALACRITTY_SOCKET", TerminalName::Alacritty),
        ("KONSOLE_VERSION", TerminalName::Konsole),
        ("GNOME_TERMINAL_SCREEN", TerminalName::GnomeTerminal),
        ("VTE_VERSION", TerminalName::Vte),
        ("WT_SESSION", TerminalName::WindowsTerminal),
    ];
    if let Some(name) = MARKERS
        .iter()
        .find_map(|(key, name)| env.has_non_empty(key).then_some(*name))
    {
        return Some(name);
    }
    (env.lower("TERMINAL_EMULATOR") == "jetbrains-jediterm").then_some(TerminalName::JetBrains)
}

fn terminal_from_term(term: &str) -> TerminalName {
    if term == "dumb" {
        TerminalName::Dumb
    } else if term == GHOSTTY_TERM || term.contains("ghostty") {
        TerminalName::Ghostty
    } else if term.contains("kitty") {
        TerminalName::Kitty
    } else if term == "alacritty" {
        TerminalName::Alacritty
    } else if term == "wezterm" || term == "wezterm-mux" {
        TerminalName::WezTerm
    } else {
        TerminalName::Unknown
    }
}

fn color_disabled(env: &Env<'_>, force: Option<&str>, term: &str) -> bool {
    force == Some("0") || (force.is_none() && (env.has_var("NO_COLOR") || term == "dumb"))
}

fn forced_color_level(env: &Env<'_>, force: Option<&str>, term: &str) -> Option<ColorLevel> {
    if color_disabled(env, force, term) {
        return Some(ColorLevel::Unknown);
    }
    match force {
        Some("1") => Some(ColorLevel::Ansi16),
        Some("2") => Some(ColorLevel::Ansi256),
        Some("3") => Some(ColorLevel::TrueColor),
        _ => None,
    }
}

fn has_explicit_truecolor(env: &Env<'_>, term: &str) -> bool {
    let colorterm = env.lower("COLORTERM");
    colorterm == "truecolor" || colorterm == "24bit" || term.ends_with("-direct")
}

fn clicolor_forced(env: &Env<'_>) -> bool {
    env.var("CLICOLOR_FORCE")
        .is_some_and(|value| !value.is_empty() && value != "0")
}

fn supports_direct_truecolor(terminal: TerminalName) -> bool {
    const TRUECOLOR_TERMINALS: &[TerminalName] = &[
        TerminalName::Ghostty,
        TerminalName::Kitty,
        TerminalName::WezTerm,
        TerminalName::WarpTerminal,
        TerminalName::Iterm2,
        TerminalName::Alacritty,
        TerminalName::VsCode,
        TerminalName::Zed,
        TerminalName::WindowsTerminal,
        TerminalName::JetBrains,
    ];
    TRUECOLOR_TERMINALS.contains(&terminal)
}

fn explicit_or_ghostty_truecolor(
    env: &Env<'_>,
    term: &str,
    force: Option<&str>,
    forced_basic: bool,
) -> bool {
    let has_force = force.is_some_and(|value| !value.is_empty());
    // SSH forwards TERM=xterm-ghostty without COLORTERM; check TERM itself rather than
    // inherited outer variables when a multiplexer may advertise a narrower palette.
    has_explicit_truecolor(env, term)
        || (env.has_non_empty("WT_SESSION") && !has_force)
        || (term == GHOSTTY_TERM && force.is_none() && !forced_basic)
}

fn supports_truecolor(
    env: &Env<'_>,
    terminal: TerminalName,
    multiplexer: Option<Multiplexer>,
    term: &str,
    force: Option<&str>,
) -> bool {
    let forced_basic = clicolor_forced(env);
    if explicit_or_ghostty_truecolor(env, term, force, forced_basic) {
        return true;
    }
    let restricted_mux = matches!(multiplexer, Some(Multiplexer::Tmux | Multiplexer::Screen));
    !restricted_mux
        && terminal != TerminalName::Herdr
        && !forced_basic
        && supports_direct_truecolor(terminal)
}

fn detect_color_level(
    env: &Env<'_>,
    terminal: TerminalName,
    multiplexer: Option<Multiplexer>,
) -> ColorLevel {
    let force = env.var("FORCE_COLOR");
    let term = env.lower("TERM");
    if let Some(level) = forced_color_level(env, force.as_deref(), &term) {
        return level;
    }
    if supports_truecolor(env, terminal, multiplexer, &term, force.as_deref()) {
        return ColorLevel::TrueColor;
    }
    let has_force = force.as_deref().is_some_and(|value| !value.is_empty());
    let term_256 = ["256", "direct", "kitty", "tmux", "screen"]
        .iter()
        .any(|hint| term.contains(hint));
    if has_force || env.has_non_empty("COLORTERM") || term_256 || env.has_non_empty("TERM_PROGRAM")
    {
        ColorLevel::Ansi256
    } else if term.is_empty() {
        ColorLevel::Unknown
    } else {
        ColorLevel::Ansi16
    }
}

fn detect_reflow_cap(env: &Env<'_>, terminal: TerminalName) -> usize {
    if terminal == TerminalName::VsCode || env.has_var("VSCODE_INJECTION") {
        return 1_000;
    }
    if env.has_var("WT_SESSION") || terminal == TerminalName::WindowsTerminal {
        return 9_001;
    }
    match terminal {
        TerminalName::WezTerm => 3_500,
        TerminalName::Alacritty => 10_000,
        _ => 1_000,
    }
}

fn detect_queue_hint(terminal: TerminalName, multiplexer: Option<Multiplexer>) -> &'static str {
    if multiplexer == Some(Multiplexer::Tmux)
        || matches!(
            terminal,
            TerminalName::AppleTerminal | TerminalName::WarpTerminal | TerminalName::VsCode
        )
    {
        "shift+left"
    } else {
        "alt+up"
    }
}
