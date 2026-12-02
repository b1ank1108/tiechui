#![allow(clippy::unwrap_used)]

use std::io;
use std::io::Write;
use std::time::{Duration, Instant};

use crossterm::cursor::SetCursorStyle;
use tiechui_tui::capabilities::{
    ClipboardMode, Multiplexer, Osc52Target, TerminalCapabilities, TerminalName,
};
use tiechui_tui::palette::ColorLevel;
use tiechui_tui::terminal::{
    AlternateScroll, CursorShape, StartupProbe, has_primary_device_attributes,
    parse_alternate_scroll_report, parse_keyboard_enhancement_report,
};

fn caps(pairs: &[(&str, &str)]) -> TerminalCapabilities {
    TerminalCapabilities::from_env_with(&|key| {
        pairs
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| (*v).to_owned())
    })
}

#[test]
fn ghostty_over_ssh_upgrades_to_truecolor_without_colorterm_and_respects_overrides() {
    let ssh_ghostty = caps(&[
        ("TERM", "xterm-ghostty"),
        ("SSH_CONNECTION", "10.0.0.1 54321 10.0.0.2 22"),
    ]);
    assert_eq!(ssh_ghostty.terminal(), TerminalName::Ghostty);
    assert!(ssh_ghostty.is_ssh());
    assert_eq!(ssh_ghostty.color_level(), ColorLevel::TrueColor);
    assert_eq!(ssh_ghostty.clipboard_mode(), ClipboardMode::Osc52);
    assert!(ssh_ghostty.prefers_osc52());
    assert_eq!(ssh_ghostty.osc52_target(), Osc52Target::Direct);

    assert_eq!(
        caps(&[("TERM", "xterm-ghostty")]).color_level(),
        ColorLevel::TrueColor
    );
    assert_eq!(
        caps(&[("TERM", "xterm-ghostty"), ("CLICOLOR_FORCE", "0")]).color_level(),
        ColorLevel::TrueColor
    );
    assert_eq!(
        caps(&[("TERM", "xterm-ghostty"), ("CLICOLOR_FORCE", "1")]).color_level(),
        ColorLevel::Ansi16
    );
    assert_eq!(
        caps(&[("TERM", "xterm-ghostty"), ("FORCE_COLOR", "1")]).color_level(),
        ColorLevel::Ansi16
    );
    assert_eq!(
        caps(&[("TERM", "xterm-ghostty"), ("FORCE_COLOR", "")]).color_level(),
        ColorLevel::TrueColor
    );
    assert_eq!(
        caps(&[
            ("TERM", "xterm-ghostty"),
            ("FORCE_COLOR", ""),
            ("TMUX", "/tmp/tmux-1000/default,123,0"),
        ])
        .color_level(),
        ColorLevel::TrueColor
    );
    assert_eq!(
        caps(&[("TERM", "xterm-ghostty"), ("NO_COLOR", "")]).color_level(),
        ColorLevel::Unknown
    );
    assert_eq!(
        caps(&[("FORCE_COLOR", ""), ("NO_COLOR", "")]).color_level(),
        ColorLevel::Unknown
    );
    assert_eq!(
        caps(&[("FORCE_COLOR", ""), ("TERM", "dumb")]).color_level(),
        ColorLevel::Unknown
    );
    assert_eq!(
        caps(&[("FORCE_COLOR", "true"), ("TERM_PROGRAM", "kitty")]).color_level(),
        ColorLevel::Ansi256
    );
    assert_eq!(
        caps(&[("FORCE_COLOR", "true"), ("TERM", "xterm-ghostty")]).color_level(),
        ColorLevel::Ansi256
    );

    assert_eq!(
        caps(&[
            ("TMUX", "/tmp/tmux-1000/default,123,0"),
            ("TERM", "screen-256color"),
            (
                "GHOSTTY_RESOURCES_DIR",
                "/Applications/Ghostty.app/Resources"
            ),
        ])
        .color_level(),
        ColorLevel::Ansi256
    );
    assert_eq!(
        caps(&[
            ("STY", "1234.pts-0.host"),
            ("TERM", "screen-256color"),
            ("TERM_PROGRAM", "ghostty"),
        ])
        .color_level(),
        ColorLevel::Ansi256
    );
}

#[test]
fn vscode_devcontainer_prefers_osc52_across_direct_and_multiplexer_sessions() {
    for program in ["vscode", "VSCode"] {
        let dev = caps(&[
            ("TERM_PROGRAM", program),
            ("REMOTE_CONTAINERS", "true"),
            ("TERM", "xterm-256color"),
        ]);
        assert_eq!(dev.terminal(), TerminalName::VsCode);
        assert!(dev.is_vscode_dev_container());
        assert_eq!(dev.clipboard_mode(), ClipboardMode::PreferOsc52);
        assert!(dev.prefers_osc52());
        assert_eq!(dev.osc52_target(), Osc52Target::Direct);
        assert_eq!(dev.color_level(), ColorLevel::TrueColor);
        assert_eq!(dev.reflow_cap(), 1_000);
        assert_eq!(dev.queue_hint(), "shift+left");
    }

    let dev_tmux = caps(&[
        ("TERM_PROGRAM", "tmux"),
        ("TMUX", "/tmp/tmux-1000/default,1,0"),
        ("VSCODE_INJECTION", "1"),
        ("REMOTE_CONTAINERS", "true"),
        ("TERM", "screen-256color"),
    ]);
    assert_eq!(dev_tmux.terminal(), TerminalName::VsCode);
    assert_eq!(dev_tmux.multiplexer(), Some(Multiplexer::Tmux));
    assert!(dev_tmux.is_vscode_dev_container());
    assert_eq!(dev_tmux.clipboard_mode(), ClipboardMode::PreferOsc52);
    assert!(dev_tmux.prefers_osc52());
    assert_eq!(dev_tmux.osc52_target(), Osc52Target::Tmux);

    for non_devcontainer in [
        caps(&[("TERM_PROGRAM", "vscode")]),
        caps(&[("TERM_PROGRAM", "vscode"), ("REMOTE_CONTAINERS", "false")]),
        caps(&[("TERM_PROGRAM", "kitty"), ("REMOTE_CONTAINERS", "true")]),
    ] {
        assert!(!non_devcontainer.is_vscode_dev_container());
        assert_eq!(
            non_devcontainer.clipboard_mode(),
            ClipboardMode::FallbackOsc52
        );
        assert!(!non_devcontainer.prefers_osc52());
    }
}

#[test]
fn multiplexer_and_osc52_target_distinguish_gnu_screen_tmux_and_zellij() {
    let screen_sty = caps(&[("STY", "12345.pts-0.box"), ("TERM", "xterm-256color")]);
    assert_eq!(screen_sty.multiplexer(), Some(Multiplexer::Screen));
    assert_eq!(screen_sty.osc52_target(), Osc52Target::Screen);

    for term in ["screen", "screen-256color", "screen.xterm-256color"] {
        let screen_term = caps(&[("TERM", term)]);
        assert_eq!(screen_term.multiplexer(), Some(Multiplexer::Screen));
        assert_eq!(screen_term.osc52_target(), Osc52Target::Screen);
    }

    let tmux_with_screen_term = caps(&[
        ("TMUX", "/tmp/tmux-1000/default,42,0"),
        ("TERM", "screen-256color"),
    ]);
    assert_eq!(tmux_with_screen_term.multiplexer(), Some(Multiplexer::Tmux));
    assert_eq!(tmux_with_screen_term.osc52_target(), Osc52Target::Tmux);
    assert_eq!(tmux_with_screen_term.queue_hint(), "shift+left");

    let tmux_pane = caps(&[("TMUX_PANE", "%1"), ("TERM", "screen-256color")]);
    assert_eq!(tmux_pane.multiplexer(), Some(Multiplexer::Tmux));
    assert_eq!(tmux_pane.osc52_target(), Osc52Target::Tmux);

    let zellij = caps(&[("ZELLIJ", "0"), ("TERM", "xterm-256color")]);
    assert_eq!(zellij.multiplexer(), Some(Multiplexer::Zellij));
    assert_eq!(zellij.osc52_target(), Osc52Target::Direct);

    let plain = caps(&[("TERM", "xterm-256color")]);
    assert_eq!(plain.multiplexer(), None);
    assert_eq!(plain.osc52_target(), Osc52Target::Direct);
    assert_eq!(plain.queue_hint(), "alt+up");
}

#[test]
fn centralized_reflow_cap_and_queue_hint_match_terminal_defaults() {
    assert_eq!(caps(&[("TERM_PROGRAM", "WezTerm")]).reflow_cap(), 3_500);
    assert_eq!(caps(&[("WEZTERM_PANE", "0")]).reflow_cap(), 3_500);
    assert_eq!(caps(&[("TERM_PROGRAM", "Alacritty")]).reflow_cap(), 10_000);
    assert_eq!(caps(&[("TERM", "alacritty")]).reflow_cap(), 10_000);
    assert_eq!(caps(&[("WT_SESSION", "id")]).reflow_cap(), 9_001);
    assert_eq!(
        caps(&[("VSCODE_INJECTION", "1"), ("WT_SESSION", "id")]).reflow_cap(),
        1_000
    );
    assert_eq!(
        caps(&[("TERM_PROGRAM", "Apple_Terminal")]).queue_hint(),
        "shift+left"
    );
    assert_eq!(
        caps(&[("TERM_PROGRAM", "WarpTerminal")]).queue_hint(),
        "shift+left"
    );
    assert_eq!(caps(&[("TERM_PROGRAM", "Ghostty")]).queue_hint(), "alt+up");
}

#[test]
fn alternate_scroll_parses_decrpm_and_restores_initial_state_on_exit() -> io::Result<()> {
    assert_eq!(parse_alternate_scroll_report(b"\x1b[?1007;1$y"), Some(true));
    assert_eq!(parse_alternate_scroll_report(b"\x1b[?1007;3$y"), Some(true));
    assert_eq!(
        parse_alternate_scroll_report(b"\x1b[?1007;0$y"),
        Some(false)
    );
    assert_eq!(
        parse_alternate_scroll_report(b"\x1b[?1007;2$y"),
        Some(false)
    );
    assert_eq!(
        parse_alternate_scroll_report(b"\x1b[?1007;4$y"),
        Some(false)
    );
    assert_eq!(parse_alternate_scroll_report(b"\x1b[?1;2c"), None);
    assert!(parse_keyboard_enhancement_report(b"\x1b[?0u"));
    assert!(parse_keyboard_enhancement_report(b"\x1b[?7u"));
    assert!(parse_keyboard_enhancement_report(
        b"\x1b[?1;2c\x1b[?15u\x1b[?1007;1$y"
    ));
    assert!(!parse_keyboard_enhancement_report(b"\x1b[?u"));
    assert!(!parse_keyboard_enhancement_report(b"\x1b[?1;2u"));
    assert!(!parse_keyboard_enhancement_report(b"\x1b[?1;2c"));
    let mut overlong = b"\x1b[?".to_vec();
    overlong.extend(std::iter::repeat_n(b'1', 64));
    overlong.push(b'u');
    assert!(!parse_keyboard_enhancement_report(&overlong));
    assert!(has_primary_device_attributes(b"\x1b[?1007;1$y\x1b[?62;22c"));
    assert!(!has_primary_device_attributes(b"\x1b[?1007;1$y"));

    let untouched = AlternateScroll::new();
    untouched.set_initial(Some(true));
    let mut out = Vec::new();
    untouched.restore(&mut out)?;
    assert!(out.is_empty());

    let enabled = AlternateScroll::new();
    enabled.set_initial(Some(true));
    let mut bytes = Vec::new();
    enabled.disable(&mut bytes)?;
    assert_eq!(bytes, b"\x1b[?1007l");
    bytes.clear();
    enabled.restore(&mut bytes)?;
    assert_eq!(bytes, b"\x1b[?1007h");
    bytes.clear();
    enabled.restore(&mut bytes)?;
    assert!(bytes.is_empty());

    for initial in [Some(false), None] {
        let mode = AlternateScroll::new();
        mode.set_initial(initial);
        let mut bytes = Vec::new();
        mode.disable(&mut bytes)?;
        assert!(bytes.is_empty());
        mode.restore(&mut bytes)?;
        assert!(bytes.is_empty());
    }

    struct FailOnce(bool);
    impl Write for FailOnce {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if !self.0 {
                self.0 = true;
                return Err(io::Error::other("transient write failure"));
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let retry_mode = AlternateScroll::new();
    retry_mode.set_initial(Some(true));
    let mut out = Vec::new();
    retry_mode.disable(&mut out)?;
    assert!(retry_mode.restore(&mut FailOnce(false)).is_err());
    out.clear();
    retry_mode.restore(&mut out)?;
    assert_eq!(out, b"\x1b[?1007h");
    Ok(())
}

#[test]
fn cursor_shape_preserves_host_shape_by_default_and_resets_only_when_overridden() -> io::Result<()>
{
    let shape = CursorShape::new();
    let mut out = Vec::new();

    shape.set(&mut out, SetCursorStyle::DefaultUserShape)?;
    shape.restore(&mut out)?;
    assert!(out.is_empty());

    shape.set(&mut out, SetCursorStyle::SteadyBar)?;
    assert_eq!(out, b"\x1b[6 q");
    out.clear();
    shape.restore(&mut out)?;
    assert_eq!(out, b"\x1b[0 q");
    out.clear();
    shape.restore(&mut out)?;
    assert!(out.is_empty());

    shape.set(&mut out, SetCursorStyle::SteadyBar)?;
    assert_eq!(out, b"\x1b[6 q");
    out.clear();
    shape.set(&mut out, SetCursorStyle::DefaultUserShape)?;
    assert_eq!(out, b"\x1b[0 q");
    out.clear();
    shape.restore(&mut out)?;
    assert!(out.is_empty());
    Ok(())
}

#[cfg(unix)]
#[test]
fn startup_probe_combines_keyboard_and_alternate_scroll_behind_one_da1_barrier() {
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use tiechui_tui::terminal::probe_startup_fd;

    for (reply, expected) in [
        (
            b"\x1b[?0u\x1b[?1007;1$y\x1b[?62;22c".as_slice(),
            StartupProbe {
                alternate_scroll: Some(true),
                keyboard_enhancement: true,
            },
        ),
        (
            b"\x1b[?1007;2$y\x1b[?1;2c".as_slice(),
            StartupProbe {
                alternate_scroll: Some(false),
                keyboard_enhancement: false,
            },
        ),
        (
            b"\x1b[?7u\x1b[?1;2c".as_slice(),
            StartupProbe {
                alternate_scroll: None,
                keyboard_enhancement: true,
            },
        ),
    ] {
        let (reader, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(reply).unwrap();
        let mut query = Vec::new();
        let start = Instant::now();
        let probed = probe_startup_fd(reader.as_fd(), &mut query, Duration::from_millis(500));
        assert_eq!(query, b"\x1b[?u\x1b[?1007$p\x1b[c");
        assert_eq!(probed, expected);
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "DA1 barrier should end the probe immediately"
        );
    }

    let (reader, _peer) = UnixStream::pair().unwrap();
    let mut query = Vec::new();
    let probed = probe_startup_fd(reader.as_fd(), &mut query, Duration::from_millis(30));
    assert_eq!(query, b"\x1b[?u\x1b[?1007$p\x1b[c");
    assert_eq!(probed, StartupProbe::default());
}
