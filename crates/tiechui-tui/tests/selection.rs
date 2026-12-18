use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui_core::text::Line;
use std::time::{Duration, Instant};
use tiechui_tui::palette::ColorLevel;
use tiechui_tui::selection::{DocSource, DocView, MouseAction, Selection, Viewport};
use tiechui_tui::theme::Theme;

const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn selection(text: &str) -> Selection {
    let mut selection = Selection::default();
    selection.frame(vec![Line::from(text.to_owned())]);
    selection
}

#[test]
fn matching_release_copies_once_and_reselecting_copies_again() {
    let mut selection = selection("copy this text");
    let now = Instant::now();
    for at in [now, now + Duration::from_secs(1)] {
        selection.mouse(mouse(UP, 9, 0), at, true);
        selection.mouse(mouse(DRAG, 9, 0), at, true);
        assert!(selection.take_copy().is_none());
        selection.mouse(mouse(DOWN, 0, 0), at, true);
        assert!(selection.take_copy().is_none());
        selection.mouse(mouse(DRAG, 4, 0), at, true);
        selection.mouse(
            mouse(MouseEventKind::Up(MouseButton::Right), 9, 0),
            at,
            true,
        );
        assert!(selection.take_copy().is_none());
        selection.mouse(mouse(UP, 9, 0), at, true);
        assert_eq!(selection.take_copy().as_deref(), Some("copy this"));
        assert!(selection.active());
        selection.mouse(mouse(UP, 13, 0), at, true);
        selection.frame(vec![Line::from("copy this text")]);
        assert_eq!(selection.selected_text().as_deref(), Some("copy this"));
        assert!(selection.take_copy().is_none());
    }
}

#[test]
fn release_coordinates_include_motion_without_a_drag_event_and_preserve_padding() {
    let mut selection = selection("  copy this");
    let now = Instant::now();
    selection.mouse(mouse(DOWN, 0, 0), now, true);
    selection.mouse(mouse(UP, 6, 0), now, true);
    assert_eq!(selection.take_copy().as_deref(), Some("  copy"));
}

#[test]
fn reverse_release_uses_frozen_wide_combining_and_emoji_graphemes() {
    let mut selection = selection("  中e\u{301}👩‍💻 done");
    let now = Instant::now();
    selection.mouse(mouse(DOWN, 7, 0), now, true);
    selection.mouse(mouse(DRAG, 4, 0), now, true);
    selection.frame(vec![Line::from("stream replaced this row")]);
    selection.mouse(mouse(UP, 3, 0), now, true);
    assert_eq!(selection.take_copy().as_deref(), Some("中e\u{301}👩‍💻"));
}

#[test]
fn stationary_double_and_triple_releases_copy_the_full_word_and_line() {
    let mut selection = selection("one two three");
    let now = Instant::now();
    for (click, expected) in [(0, None), (1, Some("two")), (2, Some("one two three"))] {
        let at = now + Duration::from_millis(click * 50);
        selection.mouse(mouse(DOWN, 5, 0), at, true);
        assert!(selection.take_copy().is_none());
        let action = selection.mouse(mouse(UP, 5, 0), at, true);
        if click == 0 {
            assert!(matches!(action, MouseAction::Click(_)));
        }
        assert_eq!(selection.take_copy().as_deref(), expected);
        selection.mouse(mouse(UP, 5, 0), at, true);
        assert!(selection.take_copy().is_none());
    }
}

#[test]
fn blank_selections_never_copy_even_explicitly() {
    let mut selection = selection(" \t  ");
    let now = Instant::now();
    selection.mouse(mouse(DOWN, 0, 0), now, true);
    selection.mouse(mouse(DRAG, 20, 0), now, true);
    selection.mouse(mouse(UP, 20, 0), now, true);
    assert!(selection.take_copy().is_none());
    selection.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(selection.take_copy().is_none());
}

#[test]
fn clearing_scrolling_and_escape_cancel_gestures_and_discard_pending_copies() {
    let now = Instant::now();
    for released in [false, true] {
        for cancel in 0..4 {
            let mut selection = selection("copy this");
            selection.mouse(mouse(DOWN, 0, 0), now, true);
            selection.mouse(mouse(DRAG, 4, 0), now, true);
            if released {
                selection.mouse(mouse(UP, 4, 0), now, true);
            }
            match cancel {
                0 => selection.clear(),
                1 => {
                    selection.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                }
                2 => {
                    selection.mouse(mouse(MouseEventKind::ScrollUp, 0, 0), now, true);
                }
                _ => {
                    selection.mouse(mouse(MouseEventKind::ScrollDown, 0, 0), now, true);
                }
            }
            selection.mouse(mouse(UP, 4, 0), now, true);
            assert!(!selection.active());
            assert!(selection.take_copy().is_none());
        }
    }
}

#[test]
fn disabled_auto_copy_and_keyboard_adjustments_require_explicit_copy() {
    let now = Instant::now();
    for enabled in [false, true] {
        let mut selection = selection("copy this");
        for (kind, column) in [(DOWN, 0), (DRAG, 3), (UP, 4)] {
            selection.mouse(mouse(kind, column, 0), now, enabled);
        }
        assert_eq!(selection.take_copy().as_deref(), enabled.then_some("copy"));
        selection.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(selection.take_copy().is_none());
        for key in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SUPER),
        ] {
            assert!(selection.key(key));
            assert_eq!(selection.take_copy().as_deref(), Some("cop"));
        }
        selection.clear();
        assert!(!selection.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
    }
}

#[test]
fn document_selection_scroll_drag_extends_across_offsets_and_copies_once_on_release() {
    let doc: Vec<Line<'static>> = (0..20)
        .map(|n| Line::from(format!("L{n:02} 中e\u{301}👩‍💻 row")))
        .collect();
    let viewport = Viewport {
        top: 0,
        height: 5,
        rows: 8,
    };
    let mut offset = 0usize;
    let max_offset = doc.len() - viewport.height;
    let mut selection = Selection::default();
    let now = Instant::now();

    let view = |offset| DocView {
        source: DocSource::Main,
        viewport,
        offset,
    };

    let action = selection.doc_mouse(
        mouse(DOWN, 4, 1),
        now,
        true,
        view(offset),
        || doc.clone(),
        |_| (viewport, offset),
    );
    assert!(matches!(action, MouseAction::Handled));
    assert!(selection.active());
    assert!(selection.take_copy().is_none());

    for _ in 0..3 {
        let action = selection.doc_mouse(
            mouse(MouseEventKind::ScrollDown, 9, 3),
            now,
            true,
            view(offset),
            || panic!("snapshot must not clone again during drag"),
            |delta| {
                offset = offset.saturating_add_signed(delta).min(max_offset);
                (viewport, offset)
            },
        );
        assert!(matches!(action, MouseAction::Handled));
        assert!(selection.take_copy().is_none());
    }
    assert_eq!(offset, 9);

    let slice = selection.highlight_slice(doc[offset..offset + viewport.height].to_vec(), offset);
    assert!(slice[0].spans.iter().any(|s| {
        s.style
            .add_modifier
            .contains(ratatui_core::style::Modifier::REVERSED)
    }));

    selection.doc_mouse(
        mouse(UP, 9, 3),
        now,
        true,
        view(offset),
        || panic!("snapshot must not clone on release"),
        |_| (viewport, offset),
    );
    let copied = selection.take_copy().expect("copied cross-screen slice");
    let mut expected_lines = vec!["中e\u{301}👩‍💻 row".to_owned()];
    expected_lines.extend((2..=11).map(|n| format!("L{n:02} 中e\u{301}👩‍💻 row")));
    expected_lines.push("L12 中e\u{301}👩‍💻".to_owned());
    assert_eq!(copied, expected_lines.join("\n"));
    assert!(selection.take_copy().is_none());

    selection.doc_mouse(
        mouse(MouseEventKind::ScrollDown, 0, 2),
        now,
        true,
        view(offset),
        || panic!("snapshot must not clone after release"),
        |delta| {
            offset = offset.saturating_add_signed(delta).min(max_offset);
            (viewport, offset)
        },
    );
    assert_eq!(offset, 12);
    assert!(selection.active());
    assert!(selection.take_copy().is_none());

    let shift_down = MouseEvent {
        kind: DOWN,
        column: 13,
        row: 4,
        modifiers: KeyModifiers::SHIFT,
    };
    selection.doc_mouse(
        shift_down,
        now + Duration::from_secs(1),
        true,
        view(offset),
        || panic!("Shift+Click must reuse frozen snapshot"),
        |_| (viewport, offset),
    );
    assert!(selection.take_copy().is_none());
    selection.doc_mouse(
        mouse(UP, 13, 4),
        now + Duration::from_secs(1),
        true,
        view(offset),
        || panic!("Shift+Click release must reuse frozen snapshot"),
        |_| (viewport, offset),
    );
    let extended = selection.take_copy().expect("copied extended slice");
    let mut expected_ext = vec!["中e\u{301}👩‍💻 row".to_owned()];
    expected_ext.extend((2..=16).map(|n| format!("L{n:02} 中e\u{301}👩‍💻 row")));
    assert_eq!(extended, expected_ext.join("\n"));
}

#[test]
fn document_selection_ignores_outside_presses_and_reports_edge_autoscroll() {
    let doc: Vec<Line<'static>> = (0..16)
        .map(|n| Line::from(format!("ROW_{n:02}_END")))
        .collect();
    let pager_vp = Viewport {
        top: 1,
        height: 4,
        rows: 8,
    };
    let pager_view = |offset| DocView {
        source: DocSource::Pager,
        viewport: pager_vp,
        offset,
    };
    let mut selection = Selection::default();
    let now = Instant::now();

    for row in [0, 6] {
        let action = selection.doc_mouse(
            mouse(DOWN, 2, row),
            now,
            true,
            pager_view(4),
            || doc.clone(),
            |_| (pager_vp, 4),
        );
        assert!(matches!(action, MouseAction::Pass));
        assert!(!selection.active());
    }

    selection.doc_mouse(
        mouse(DOWN, 6, 3),
        now,
        true,
        pager_view(4),
        || doc.clone(),
        |_| (pager_vp, 4),
    );
    selection.doc_mouse(
        mouse(DRAG, 6, 0),
        now,
        true,
        pager_view(4),
        || doc.clone(),
        |_| (pager_vp, 4),
    );
    assert_eq!(selection.autoscroll_step(pager_vp, 4, 12), Some(-2));
    assert_eq!(selection.autoscroll_step(pager_vp, 0, 12), None);
    selection.apply_autoscroll(pager_vp, 0);
    selection.doc_mouse(
        mouse(UP, 6, 0),
        now,
        true,
        pager_view(0),
        || doc.clone(),
        |_| (pager_vp, 0),
    );
    let copied = selection.take_copy().expect("copied upward to top");
    let mut expected_up: Vec<String> = (0..=5).map(|n| format!("ROW_{n:02}_END")).collect();
    expected_up.push("ROW_06".to_owned());
    assert_eq!(copied, expected_up.join("\n"));

    let main_vp = Viewport {
        top: 0,
        height: 5,
        rows: 8,
    };
    let main_view = |offset| DocView {
        source: DocSource::Main,
        viewport: main_vp,
        offset,
    };
    selection.doc_mouse(
        mouse(DOWN, 1, 0),
        now + Duration::from_secs(1),
        true,
        main_view(4),
        || doc.clone(),
        |_| (main_vp, 4),
    );
    selection.doc_mouse(
        mouse(DRAG, 5, 0),
        now + Duration::from_secs(1),
        true,
        main_view(4),
        || doc.clone(),
        |_| (main_vp, 4),
    );
    assert_eq!(selection.autoscroll_step(main_vp, 4, 11), None);

    selection.doc_mouse(
        mouse(DRAG, 5, 2),
        now + Duration::from_secs(1),
        true,
        main_view(4),
        || doc.clone(),
        |_| (main_vp, 4),
    );
    selection.doc_mouse(
        mouse(DRAG, 0, 0),
        now + Duration::from_secs(1),
        true,
        main_view(4),
        || doc.clone(),
        |_| (main_vp, 4),
    );
    assert_eq!(selection.autoscroll_step(main_vp, 4, 11), Some(-2));
}

#[test]
fn modified_enter_and_arrow_keys_clear_selection_and_pass_through() {
    let now = Instant::now();
    let select_copy = || {
        let mut sel = selection("copy this text");
        sel.mouse(mouse(DOWN, 0, 0), now, false);
        sel.mouse(mouse(DRAG, 4, 0), now, false);
        sel.mouse(mouse(UP, 4, 0), now, false);
        sel
    };

    for copy_key in [
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SUPER),
        KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
    ] {
        let mut sel = select_copy();
        assert!(sel.key(copy_key), "{copy_key:?} should copy");
        assert!(sel.active());
        assert_eq!(sel.take_copy().as_deref(), Some("copy"));
    }

    for pass_key in [
        KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Right, KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT),
        KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
        KeyEvent::new(KeyCode::Esc, KeyModifiers::SHIFT),
    ] {
        let mut sel = selection("copy this text");
        sel.mouse(mouse(DOWN, 0, 0), now, true);
        sel.mouse(mouse(DRAG, 4, 0), now, true);
        sel.mouse(mouse(UP, 4, 0), now, true);
        assert!(!sel.key(pass_key), "{pass_key:?} must pass through");
        assert!(!sel.active(), "{pass_key:?} must clear selection");
        assert!(
            sel.take_copy().is_none(),
            "{pass_key:?} must discard pending copy"
        );
    }
}

#[test]
fn document_down_while_frozen_reuses_snapshot_until_selection_clears() {
    let initial: Vec<Line<'static>> = (0..10)
        .map(|n| Line::from(format!("FROZEN_{n:02}")))
        .collect();
    let grown: Vec<Line<'static>> = (0..25)
        .map(|n| Line::from(format!("GROWN_{n:02}")))
        .collect();
    let viewport = Viewport {
        top: 0,
        height: 5,
        rows: 8,
    };
    let view = DocView {
        source: DocSource::Main,
        viewport,
        offset: 5,
    };
    let now = Instant::now();
    let mut selection = Selection::default();

    selection.doc_mouse(
        mouse(DOWN, 0, 1),
        now,
        true,
        view,
        || initial.clone(),
        |_| (viewport, 5),
    );
    selection.doc_mouse(
        mouse(UP, 9, 1),
        now,
        true,
        view,
        || panic!("release must not snapshot"),
        |_| (viewport, 5),
    );
    assert_eq!(selection.take_copy().as_deref(), Some("FROZEN_06"));

    let click_at = now + Duration::from_secs(1);
    selection.doc_mouse(
        mouse(DOWN, 2, 2),
        click_at,
        true,
        view,
        || panic!("press while selection is active must keep frozen snapshot"),
        |_| (viewport, 5),
    );
    assert_eq!(selection.doc_len(), 10);
    let action = selection.doc_mouse(
        mouse(UP, 2, 2),
        click_at,
        true,
        view,
        || panic!("stationary release must not snapshot"),
        |_| (viewport, 5),
    );
    assert!(matches!(action, MouseAction::Click(_)));
    assert!(!selection.active());

    let next_view = DocView {
        source: DocSource::Main,
        viewport,
        offset: 20,
    };
    selection.doc_mouse(
        mouse(DOWN, 0, 4),
        click_at + Duration::from_secs(1),
        true,
        next_view,
        || grown.clone(),
        |_| (viewport, 20),
    );
    selection.doc_mouse(
        mouse(UP, 8, 4),
        click_at + Duration::from_secs(1),
        true,
        next_view,
        || panic!("release must not snapshot"),
        |_| (viewport, 20),
    );
    assert_eq!(selection.take_copy().as_deref(), Some("GROWN_24"));
}

#[test]
fn bottom_row_wheel_scroll_with_shrinking_viewport_never_triggers_downward_autoscroll() {
    let lines: Vec<Line<'static>> = (0..20)
        .map(|n| Line::from(format!("LINE_{n:02}_END")))
        .collect();
    let full_vp = Viewport {
        top: 0,
        height: 6,
        rows: 10,
    };
    let hinted_vp = Viewport {
        top: 0,
        height: 5,
        rows: 10,
    };
    let mut selection = Selection::default();
    let now = Instant::now();
    let view = DocView {
        source: DocSource::Main,
        viewport: full_vp,
        offset: 14,
    };
    selection.doc_mouse(
        mouse(DOWN, 11, 5),
        now,
        true,
        view,
        || lines.clone(),
        |_| (full_vp, 14),
    );
    selection.doc_mouse(
        mouse(DRAG, 4, 5),
        now,
        true,
        view,
        || panic!("drag must not snapshot"),
        |_| (full_vp, 14),
    );
    assert_eq!(selection.autoscroll_step(full_vp, 14, 14), None);

    selection.doc_mouse(
        mouse(MouseEventKind::ScrollUp, 4, 5),
        now,
        true,
        view,
        || panic!("scroll must not snapshot"),
        |_| (hinted_vp, 11),
    );
    assert_eq!(selection.autoscroll_step(hinted_vp, 11, 15), None);
}

#[test]
fn zero_length_drags_leave_selection_inactive_without_breaking_multi_click() {
    let now = Instant::now();
    let mut panel = selection("short line");
    for (kind, col) in [(DOWN, 25), (DRAG, 35), (UP, 35)] {
        let action = panel.mouse(mouse(kind, col, 0), now, true);
        assert!(matches!(action, MouseAction::Handled));
    }
    assert!(!panel.active());
    assert!(panel.take_copy().is_none());
    assert!(!panel.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));

    for (kind, col) in [(DOWN, 2), (DRAG, 7), (DRAG, 2), (UP, 2)] {
        let action = panel.mouse(mouse(kind, col, 0), now + Duration::from_secs(1), true);
        assert!(matches!(action, MouseAction::Handled));
    }
    assert!(!panel.active());
    assert!(panel.take_copy().is_none());

    let doc = vec![Line::from("FIRST"), Line::from("SECOND")];
    let vp = Viewport {
        top: 0,
        height: 6,
        rows: 9,
    };
    let view = DocView {
        source: DocSource::Main,
        viewport: vp,
        offset: 0,
    };
    let mut doc_sel = Selection::default();
    for (kind, col, row) in [(DOWN, 3, 4), (DRAG, 12, 5), (UP, 12, 5)] {
        let action = doc_sel.doc_mouse(
            mouse(kind, col, row),
            now,
            true,
            view,
            || doc.clone(),
            |_| (vp, 0),
        );
        assert!(matches!(action, MouseAction::Handled));
    }
    assert!(!doc_sel.active());
    assert!(doc_sel.doc_lines(DocSource::Main).is_none());
    assert!(doc_sel.take_copy().is_none());

    for (kind, col) in [(DOWN, 1), (DRAG, 4), (DRAG, 1), (UP, 1)] {
        let action = doc_sel.doc_mouse(
            mouse(kind, col, 0),
            now + Duration::from_secs(1),
            true,
            view,
            || doc.clone(),
            |_| (vp, 0),
        );
        assert!(matches!(action, MouseAction::Handled));
    }
    assert!(!doc_sel.active());

    let click_at = now + Duration::from_secs(2);
    doc_sel.doc_mouse(
        mouse(DOWN, 1, 0),
        click_at,
        true,
        view,
        || doc.clone(),
        |_| (vp, 0),
    );
    let click_release = doc_sel.doc_mouse(
        mouse(UP, 1, 0),
        click_at,
        true,
        view,
        || doc.clone(),
        |_| (vp, 0),
    );
    assert!(matches!(click_release, MouseAction::Click(_)));
    assert!(!doc_sel.active());

    let dbl_at = click_at + Duration::from_millis(100);
    doc_sel.doc_mouse(
        mouse(DOWN, 1, 0),
        dbl_at,
        true,
        view,
        || doc.clone(),
        |_| (vp, 0),
    );
    doc_sel.doc_mouse(
        mouse(UP, 1, 0),
        dbl_at,
        true,
        view,
        || doc.clone(),
        |_| (vp, 0),
    );
    assert_eq!(doc_sel.take_copy().as_deref(), Some("FIRST"));
}

#[test]
fn copying_code_rows_drops_the_gutter_and_restores_fences_around_mixed_selections() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let lines = tiechui_tui::cells::assistant(
        "Intro\n\n```rust\nfn main() {\n\n    let x = 1;\n}\n```\n\nOutro\n\n```\nplain\n```",
        80,
        &theme,
    );
    let copy = |from: (u16, u16), to: (u16, u16)| {
        let mut selection = Selection::default();
        selection.frame(lines.clone());
        let now = Instant::now();
        selection.mouse(mouse(DOWN, from.0, from.1), now, true);
        selection.mouse(mouse(UP, to.0, to.1), now, true);
        selection.take_copy()
    };
    assert_eq!(
        copy((0, 0), (80, 8)).as_deref(),
        Some("• Intro\n\n```rust\nfn main() {\n\n    let x = 1;\n}\n```\n\n  Outro")
    );
    assert_eq!(
        copy((0, 3), (80, 6)).as_deref(),
        Some("fn main() {\n\n    let x = 1;\n}")
    );
    assert_eq!(copy((8, 5), (13, 5)).as_deref(), Some("let x"));
    assert_eq!(
        copy((0, 5), (80, 8)).as_deref(),
        Some("```rust\n    let x = 1;\n}\n```\n\n  Outro")
    );
    assert_eq!(
        copy((0, 8), (80, 10)).as_deref(),
        Some("  Outro\n\n```\nplain\n```")
    );
}
