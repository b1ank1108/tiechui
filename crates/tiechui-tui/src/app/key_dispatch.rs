use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tiechui_protocol::{ApprovalDecision, InputDelivery, Op};

use super::{App, Armed, Exit};
use crate::Target;
use crate::composer::Composer;
use crate::pager::Pager;
use crate::paste_burst::CharDecision;
use crate::prompt::{self, Prompt};
use crate::resume;
use crate::select;
use crate::status_picker::Outcome as StatusOutcome;

/// Distinct overlay/panel slots owned by `App`, ordered by key-dispatch priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PanelSlot {
    ThemePicker,
    Agents,
    Shells,
    Side,
    Context,
    Pager,
    Resume,
    Prompt,
    Select,
    StatusPicker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PanelLayer {
    Fullscreen,
    BottomModal,
}

struct PanelRule {
    slot: PanelSlot,
    layer: PanelLayer,
    blocks_background_turns: bool,
    blocks_clipboard: bool,
    is_open: fn(&App) -> bool,
    is_flag_set: fn(&App) -> bool,
    dispatch: fn(&mut App, KeyEvent, Instant) -> Exit,
}

/// Unified panel coexistence metadata and front-to-back key-dispatch priority table.
const PANEL_RULES: [PanelRule; 10] = [
    PanelRule {
        slot: PanelSlot::ThemePicker,
        layer: PanelLayer::BottomModal,
        blocks_background_turns: true,
        blocks_clipboard: true,
        is_open: |app| app.theme_picker.is_some(),
        is_flag_set: |app| app.theme_picker.is_some(),
        dispatch: |app, key, _| app.dispatch_theme_picker_key(key),
    },
    PanelRule {
        slot: PanelSlot::Agents,
        layer: PanelLayer::Fullscreen,
        blocks_background_turns: false,
        blocks_clipboard: true,
        is_open: |app| app.agents_visible && app.agents.is_some(),
        is_flag_set: |app| app.agents_visible,
        dispatch: |app, key, _| app.dispatch_agents_key(key),
    },
    PanelRule {
        slot: PanelSlot::Shells,
        layer: PanelLayer::Fullscreen,
        blocks_background_turns: false,
        blocks_clipboard: true,
        is_open: |app| app.shells_visible && app.shells.is_some(),
        is_flag_set: |app| app.shells_visible,
        dispatch: |app, key, _| app.dispatch_shells_key(key),
    },
    PanelRule {
        slot: PanelSlot::Side,
        layer: PanelLayer::Fullscreen,
        blocks_background_turns: false,
        blocks_clipboard: false,
        is_open: |app| app.side_visible && app.side.is_some(),
        is_flag_set: |app| app.side_visible,
        dispatch: |app, key, _| app.dispatch_side_key(key),
    },
    PanelRule {
        slot: PanelSlot::Context,
        layer: PanelLayer::Fullscreen,
        blocks_background_turns: false,
        blocks_clipboard: true,
        is_open: |app| app.context_panel.is_some(),
        is_flag_set: |app| app.context_panel.is_some(),
        dispatch: |app, key, _| app.dispatch_context_panel_key(key),
    },
    PanelRule {
        slot: PanelSlot::Pager,
        layer: PanelLayer::Fullscreen,
        blocks_background_turns: false,
        blocks_clipboard: true,
        is_open: |app| app.pager.is_some(),
        is_flag_set: |app| app.pager.is_some(),
        dispatch: |app, key, _| app.dispatch_pager_key(key),
    },
    PanelRule {
        slot: PanelSlot::Resume,
        layer: PanelLayer::Fullscreen,
        blocks_background_turns: true,
        blocks_clipboard: true,
        is_open: |app| app.resume.is_some(),
        is_flag_set: |app| app.resume.is_some(),
        dispatch: |app, key, _| app.dispatch_resume_key(key),
    },
    PanelRule {
        slot: PanelSlot::Prompt,
        layer: PanelLayer::BottomModal,
        blocks_background_turns: true,
        blocks_clipboard: true,
        is_open: |app| app.prompt.is_some(),
        is_flag_set: |app| app.prompt.is_some(),
        dispatch: |app, key, now| app.dispatch_prompt_key(key, now),
    },
    PanelRule {
        slot: PanelSlot::Select,
        layer: PanelLayer::BottomModal,
        blocks_background_turns: true,
        blocks_clipboard: false,
        is_open: |app| app.select.is_some(),
        is_flag_set: |app| app.select.is_some(),
        dispatch: |app, key, _| app.dispatch_select_key(key),
    },
    PanelRule {
        slot: PanelSlot::StatusPicker,
        layer: PanelLayer::BottomModal,
        blocks_background_turns: true,
        blocks_clipboard: false,
        is_open: |app| app.picker.is_some(),
        is_flag_set: |app| app.picker.is_some(),
        dispatch: |app, key, _| app.dispatch_status_picker_key(key),
    },
];

type ComposerEdit = fn(&mut Composer);

const CTRL_EDIT_BINDINGS: [(char, ComposerEdit); 13] = [
    ('a', Composer::home),
    ('e', Composer::end),
    ('b', Composer::left),
    ('f', Composer::right),
    ('w', Composer::delete_word_backward),
    ('u', Composer::delete_to_line_start),
    ('k', Composer::delete_to_line_end),
    ('y', Composer::yank),
    ('j', Composer::newline),
    // Ctrl+- arrives as Ctrl+_ or Ctrl+7 without the kitty protocol.
    ('-', Composer::undo),
    ('_', Composer::undo),
    ('7', Composer::undo),
    ('\x1f', Composer::undo),
];

impl PanelSlot {
    pub(super) const fn layer(self) -> PanelLayer {
        match self {
            Self::Agents
            | Self::Shells
            | Self::Side
            | Self::Context
            | Self::Pager
            | Self::Resume => PanelLayer::Fullscreen,
            Self::ThemePicker | Self::Prompt | Self::Select | Self::StatusPicker => {
                PanelLayer::BottomModal
            }
        }
    }

    /// Explicit coexistence rule: a background approval/input `Prompt` may wait behind
    /// an active `Fullscreen` panel; all other panel pairs are mutually exclusive.
    pub(super) const fn coexists_with(self, other: Self) -> bool {
        matches!(
            (self.layer(), self, other.layer(), other),
            (PanelLayer::Fullscreen, _, _, Self::Prompt)
                | (_, Self::Prompt, PanelLayer::Fullscreen, _)
        )
    }
}

enum KeyRoute {
    Handled(Exit),
    Pass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewportJump {
    Top,
    Bottom,
}

const ALT_SHIFT: KeyModifiers = KeyModifiers::ALT.union(KeyModifiers::SHIFT);

fn is_alt_angle_or_shifted(ch: char, modifiers: KeyModifiers, angle: char, base: char) -> bool {
    (ch == angle && (modifiers == KeyModifiers::ALT || modifiers == ALT_SHIFT))
        || (ch == base && modifiers == ALT_SHIFT)
}

pub(super) fn viewport_jump_key(key: KeyEvent) -> Option<ViewportJump> {
    match key.code {
        KeyCode::Home if key.modifiers == KeyModifiers::CONTROL => Some(ViewportJump::Top),
        KeyCode::End if key.modifiers == KeyModifiers::CONTROL => Some(ViewportJump::Bottom),
        KeyCode::Char(ch) if is_alt_angle_or_shifted(ch, key.modifiers, '<', ',') => {
            Some(ViewportJump::Top)
        }
        KeyCode::Char(ch) if is_alt_angle_or_shifted(ch, key.modifiers, '>', '.') => {
            Some(ViewportJump::Bottom)
        }
        _ => None,
    }
}

fn is_ctrl_b(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('b')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
}

/// Maps Ctrl+C / Ctrl+D sent as raw control chars or under common non-ASCII keyboard layouts
/// (e.g. Cyrillic `с`/`в`, Greek `ψ`/`δ`, Hebrew `ב`/`ג`, Arabic `ؤ`/`ي`, Hangul `ㅊ`/`ㅇ`)
/// back to ASCII `'c'` / `'d'` with `CONTROL`.
pub(crate) fn normalize_ctrl_key(mut key: KeyEvent) -> KeyEvent {
    match key.code {
        KeyCode::Char('\x03')
            if !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            key.code = KeyCode::Char('c');
            key.modifiers |= KeyModifiers::CONTROL;
        }
        KeyCode::Char('\x04')
            if !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            key.code = KeyCode::Char('d');
            key.modifiers |= KeyModifiers::CONTROL;
        }
        KeyCode::Char(ch)
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            let mapped = match ch {
                // Russian / Ukrainian / Belarusian / Bulgarian / Macedonian (QWERTY physical C)
                'с' | 'С' | 'ψ' | 'Ψ' | 'ב' | 'ؤ' | 'ز' | 'ც' | 'ց' | 'ㅊ' | 'แ' => {
                    Some('c')
                }
                // QWERTY physical D
                'в' | 'В' | 'δ' | 'Δ' | 'ג' | 'ي' | 'ی' | 'დ' | 'դ' | 'ㅇ' | 'ก' => {
                    Some('d')
                }
                _ => None,
            };
            if let Some(ascii) = mapped {
                key.code = KeyCode::Char(ascii);
            }
        }
        _ => {}
    }
    key
}

fn is_plain_text_modifiers(modifiers: KeyModifiers) -> bool {
    !modifiers.intersects(
        KeyModifiers::CONTROL
            | KeyModifiers::ALT
            | KeyModifiers::SUPER
            | KeyModifiers::HYPER
            | KeyModifiers::META,
    )
}

fn is_ctrl_redo(ch: char, alt: bool, shift: bool) -> bool {
    (shift && matches!(ch, 'z' | 'Z' | 'y' | 'Y')) || (alt && matches!(ch, '-' | '_' | '7'))
}

fn is_rewind_commit_decision(decision: &ApprovalDecision) -> bool {
    let ApprovalDecision::Accept {
        content: Some(value),
    } = decision
    else {
        return false;
    };
    matches!(
        value.get("action").and_then(serde_json::Value::as_str),
        Some("both" | "conversation" | "code" | "recover")
    )
}

fn burst_control_char(key: KeyEvent) -> Option<char> {
    if key.modifiers.is_empty() {
        match key.code {
            KeyCode::Enter => Some('\r'),
            KeyCode::Tab => Some('\t'),
            _ => None,
        }
    } else if key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL {
        Some('\n')
    } else {
        None
    }
}

impl App {
    fn active_panel_rule(&self) -> Option<&'static PanelRule> {
        PANEL_RULES.iter().find(|rule| (rule.is_open)(self))
    }

    #[cfg(test)]
    pub(super) fn active_panel(&self) -> Option<PanelSlot> {
        self.active_panel_rule().map(|rule| rule.slot)
    }

    pub(super) fn has_fullscreen_panel(&self) -> bool {
        PANEL_RULES
            .iter()
            .any(|rule| rule.layer == PanelLayer::Fullscreen && (rule.is_flag_set)(self))
    }

    pub(super) fn can_open_fullscreen_panel(&self) -> bool {
        PANEL_RULES
            .iter()
            .filter(|rule| (rule.is_flag_set)(self))
            .all(|rule| rule.layer != PanelLayer::Fullscreen && rule.slot != PanelSlot::Prompt)
    }

    pub(super) fn waiting_prompt_behind(&self, front: PanelSlot) -> bool {
        self.prompt.is_some() && front.coexists_with(PanelSlot::Prompt)
    }

    pub(super) fn has_inline_popup(&self) -> bool {
        self.menu.is_some()
            || self.arg_menu.is_some()
            || self.mention.is_some()
            || self.resource_picker.is_some()
    }

    pub(super) fn has_modal_overlay(&self) -> bool {
        PANEL_RULES.iter().any(|rule| (rule.is_flag_set)(self))
            || self.help
            || self.has_inline_popup()
    }

    pub(super) fn blocks_background_turns(&self) -> bool {
        !self.composer.is_empty()
            || PANEL_RULES
                .iter()
                .any(|rule| rule.blocks_background_turns && (rule.is_open)(self))
    }

    pub(super) fn blocks_clipboard_paste(&self) -> bool {
        !self.focused
            || PANEL_RULES
                .iter()
                .any(|rule| rule.blocks_clipboard && (rule.is_flag_set)(self))
    }

    pub(super) fn escape_ready(&self, modal: bool, selecting: bool) -> bool {
        !modal
            && !selecting
            && (!self.fullscreen || self.main_view.following())
            && !self.running()
            && self.focused
            && !self.composer.text().trim_start().starts_with('!')
    }

    pub(super) fn should_interrupt_idle_goal(
        &self,
        modal: bool,
        selecting: bool,
        key: KeyEvent,
        now: Instant,
    ) -> bool {
        if modal || selecting || self.goal_status.is_none() {
            return false;
        }
        if self.running() && self.steer_interrupt_guard_active(now) {
            return false;
        }
        if key.code == KeyCode::Esc {
            return !self.fullscreen || self.main_view.following();
        }
        key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)
    }

    pub(super) fn dispatch_with_alt_escape(
        &mut self,
        key: KeyEvent,
        ready: bool,
        escape_pending: bool,
        now: Instant,
    ) -> Exit {
        if key.code == KeyCode::Esc && key.modifiers == KeyModifiers::ALT {
            let plain_escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
            let exit = self.dispatch_key_pipeline(plain_escape, false, now);
            if ready {
                return self.dispatch_key_pipeline(plain_escape, false, now);
            }
            return exit;
        }
        self.dispatch_key_pipeline(key, escape_pending, now)
    }

    /// Unified key-dispatch pipeline with uniform up-front `KeyEventKind::Release` filtering.
    pub(super) fn dispatch_key_pipeline(
        &mut self,
        key: KeyEvent,
        escape_pending: bool,
        now: Instant,
    ) -> Exit {
        if key.kind == KeyEventKind::Release {
            return Exit::Running;
        }
        self.sync_selection_surface();
        if self.handle_selection_key(key) {
            return Exit::Running;
        }
        if let Some(rule) = self.active_panel_rule() {
            self.flush_and_clear_paste_burst();
            return (rule.dispatch)(self, key, now);
        }
        if self.handle_composer_selection_key(key) {
            return Exit::Running;
        }
        if let KeyRoute::Handled(exit) =
            self.try_viewport_or_panel_shortcut(key, escape_pending, now)
        {
            return exit;
        }
        if let KeyRoute::Handled(exit) = self.try_burst_key(key, now) {
            return exit;
        }
        self.dispatch_composer_stage(key, now)
    }

    fn dispatch_theme_picker_key(&mut self, key: KeyEvent) -> Exit {
        let Some(picker) = &mut self.theme_picker else {
            return Exit::Running;
        };
        use crate::theme_picker::Outcome;
        match picker.key(key) {
            Outcome::Preview(syntax) => self.theme.syntax = syntax,
            Outcome::Cancel(syntax) => {
                self.theme.syntax = syntax;
                self.theme_picker = None;
            }
            Outcome::Save(name) => {
                self.theme_name = name.clone();
                self.save_theme = Some(name);
                self.theme_picker = None;
            }
        }
        self.theme_changed();
        Exit::Running
    }

    fn dispatch_agents_key(&mut self, key: KeyEvent) -> Exit {
        let Some(panel) = &mut self.agents else {
            return Exit::Running;
        };
        match panel.key(key) {
            crate::subagents::Outcome::Open => {}
            crate::subagents::Outcome::Close => self.agents_visible = false,
            crate::subagents::Outcome::Send(data) => {
                self.send(Op::CommandInput {
                    name: "subagents".into(),
                    data,
                });
            }
        }
        Exit::Running
    }

    fn dispatch_shells_key(&mut self, key: KeyEvent) -> Exit {
        let Some(panel) = &mut self.shells else {
            return Exit::Running;
        };
        match panel.key(key) {
            crate::shells::Outcome::Open => {}
            crate::shells::Outcome::Close => {
                self.shells_visible = false;
                self.send(Op::CommandInput {
                    name: "shells".into(),
                    data: serde_json::json!({ "close": true }),
                });
            }
            crate::shells::Outcome::Send(data) => {
                self.send(Op::CommandInput {
                    name: "shells".into(),
                    data,
                });
            }
        }
        Exit::Running
    }

    fn dispatch_side_key(&mut self, key: KeyEvent) -> Exit {
        let Some(side) = &mut self.side else {
            return Exit::Running;
        };
        match side.key(key, &self.status_line) {
            crate::btw::Outcome::Open => {}
            crate::btw::Outcome::Switch => self.side_visible = false,
            crate::btw::Outcome::Save(config) => {
                self.status_line = config.clone();
                self.save = Some(config);
            }
            crate::btw::Outcome::Action(action) => {
                if let Ok(data) = serde_json::to_value(action) {
                    self.send(Op::CommandInput {
                        name: "btw".into(),
                        data,
                    });
                }
            }
            crate::btw::Outcome::Model(spec) => {
                let arguments = match spec {
                    Some(spec) => format!("model {spec}"),
                    None => {
                        self.side_visible = false;
                        "model".into()
                    }
                };
                self.send(Op::RunCommand {
                    name: "btw".into(),
                    arguments,
                });
            }
        }
        Exit::Running
    }

    fn dispatch_context_panel_key(&mut self, key: KeyEvent) -> Exit {
        if let Some(panel) = &mut self.context_panel
            && !panel.key(key)
        {
            self.context_panel = None;
        }
        Exit::Running
    }

    fn dispatch_pager_key(&mut self, key: KeyEvent) -> Exit {
        if let Some(pager) = &mut self.pager
            && !pager.key(key)
        {
            self.pager = None;
        }
        Exit::Running
    }

    fn dispatch_resume_key(&mut self, key: KeyEvent) -> Exit {
        let Some(resume) = &mut self.resume else {
            return Exit::Running;
        };
        let fresh = self.thread.is_none();
        match resume.key(key) {
            resume::Outcome::Open => {}
            resume::Outcome::Quit => return Exit::Quit,
            resume::Outcome::Pick(path) => {
                self.resume = None;
                self.switch = Some(Target::Resume(path));
            }
            resume::Outcome::Cancel => {
                self.resume = None;
                // Leaving the startup picker starts a new session.
                if fresh {
                    self.switch = Some(Target::New);
                }
            }
        }
        Exit::Running
    }

    fn dispatch_prompt_key(&mut self, key: KeyEvent, now: Instant) -> Exit {
        let Some((approval_id, turn_id, prompt)) = &mut self.prompt else {
            return Exit::Running;
        };
        let is_rewind = matches!(prompt, Prompt::Rewind(_));
        let (decision, interrupt) = match prompt.key(key) {
            prompt::Outcome::Open => return Exit::Running,
            prompt::Outcome::Answer(decision) => (decision, false),
            prompt::Outcome::Interrupt(decision) => (decision, true),
        };
        let approval_id = approval_id.clone();
        let turn_id = turn_id.clone();
        let discard = is_rewind && is_rewind_commit_decision(&decision);
        self.close_prompt(now);
        if discard {
            self.clear_typeahead();
        }
        self.send(Op::ApprovalResponse {
            approval_id,
            turn_id: turn_id.clone(),
            decision,
        });
        if interrupt
            && let Some(main_turn) = self.turn.clone()
            && turn_id.as_ref().is_none_or(|id| id == &main_turn)
        {
            self.send(Op::Interrupt { turn_id: main_turn });
        }
        Exit::Running
    }

    fn dispatch_select_key(&mut self, key: KeyEvent) -> Exit {
        let Some(select) = &mut self.select else {
            return Exit::Running;
        };
        match select.key(key) {
            select::Outcome::Open => {}
            select::Outcome::Cancel => self.select = None,
            select::Outcome::Pick(ops) => {
                self.select = None;
                ops.into_iter().for_each(|op| self.pick(op));
            }
        }
        Exit::Running
    }

    fn dispatch_status_picker_key(&mut self, key: KeyEvent) -> Exit {
        let Some(picker) = &mut self.picker else {
            return Exit::Running;
        };
        match picker.key(key) {
            StatusOutcome::Open => {}
            StatusOutcome::Cancel => self.picker = None,
            StatusOutcome::Save(config) => {
                self.picker = None;
                self.status_line = config.clone();
                self.save = Some(config);
            }
        }
        Exit::Running
    }

    fn handle_composer_selection_key(&mut self, key: KeyEvent) -> bool {
        if self.composer.selection().is_none() {
            return false;
        }
        if key.code == KeyCode::Esc {
            self.composer.clear_selection();
            return true;
        }
        let copy = matches!(key.code, KeyCode::Char('c' | 'C'))
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
            && !key.modifiers.contains(KeyModifiers::ALT);
        if copy {
            if let Some(text) = self
                .composer
                .selected_text()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
            {
                self.composer_copy = Some(text);
            }
            self.composer.clear_selection();
            return true;
        }
        false
    }

    fn flush_and_clear_paste_burst(&mut self) {
        self.flush_paste_burst_immediately();
        self.paste_burst.clear_window_after_non_char();
    }

    fn try_viewport_or_panel_shortcut(
        &mut self,
        key: KeyEvent,
        escape_pending: bool,
        now: Instant,
    ) -> KeyRoute {
        if self.try_main_view_scroll_key(key, escape_pending, now)
            || self.try_open_subagents_shortcut(key)
        {
            return KeyRoute::Handled(Exit::Running);
        }
        if self.side.is_some() && crate::btw::switch_key(key, self.composer.is_empty()) {
            self.flush_and_clear_paste_burst();
            self.side_visible = true;
            return KeyRoute::Handled(Exit::Running);
        }
        KeyRoute::Pass
    }

    fn main_view_scroll_blocked(&self) -> bool {
        !self.fullscreen || self.has_inline_popup()
    }

    fn apply_main_view_jump(&mut self, jump: ViewportJump) {
        self.flush_and_clear_paste_burst();
        self.armed = None;
        self.jump = None;
        match jump {
            ViewportJump::Top => self.main_view.scroll(isize::MIN),
            ViewportJump::Bottom => self.follow_main_view(),
        }
    }

    fn can_follow_with_key(&self, key: KeyEvent, escape_pending: bool, now: Instant) -> bool {
        if self.help || self.main_view.following() {
            return false;
        }
        key.code == KeyCode::Esc
            || (key.code == KeyCode::Enter
                && key.modifiers.is_empty()
                && !escape_pending
                && self.composer.is_empty()
                && !self.paste_burst.is_active()
                && !self
                    .paste_burst
                    .newline_should_insert_instead_of_submit(now))
    }

    fn try_main_view_scroll_key(
        &mut self,
        key: KeyEvent,
        escape_pending: bool,
        now: Instant,
    ) -> bool {
        if self.main_view_scroll_blocked() {
            return false;
        }
        if let Some(jump) = viewport_jump_key(key) {
            self.apply_main_view_jump(jump);
            return true;
        }
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.flush_and_clear_paste_burst();
            self.armed = None;
            self.jump = None;
            self.main_view.key(key);
            return true;
        }
        if self.can_follow_with_key(key, escape_pending, now) {
            self.flush_and_clear_paste_burst();
            self.armed = None;
            self.jump = None;
            self.follow_main_view();
            return true;
        }
        false
    }

    fn try_open_subagents_shortcut(&mut self, key: KeyEvent) -> bool {
        if self.composer.is_empty()
            && !self.paste_burst.is_active()
            && key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Left | KeyCode::Right)
            && self.commands.iter().any(|c| c.info.name == "subagents")
        {
            self.flush_and_clear_paste_burst();
            self.send(Op::RunCommand {
                name: "subagents".into(),
                arguments: String::new(),
            });
            return true;
        }
        false
    }

    fn try_burst_key(&mut self, key: KeyEvent, now: Instant) -> KeyRoute {
        if self.jump.is_some() || self.help {
            self.flush_and_clear_paste_burst();
            return KeyRoute::Pass;
        }
        self.flush_paste_burst(now);
        if is_plain_text_modifiers(key.modifiers)
            && let KeyCode::Char(ch) = key.code
        {
            return self.handle_burst_plain_char(ch, now);
        }
        if let Some(ctrl_ch) = burst_control_char(key) {
            return self.handle_burst_control_whitespace(key, ctrl_ch, now);
        }
        self.flush_and_clear_paste_burst();
        KeyRoute::Pass
    }

    fn take_burst_retro_prefix(&mut self, retro_chars: u16) -> String {
        self.composer
            .take_retro_prefix(usize::from(retro_chars))
            .unwrap_or_default()
    }

    fn handle_burst_plain_char(&mut self, ch: char, now: Instant) -> KeyRoute {
        match self.paste_burst.on_plain_char(now) {
            None => KeyRoute::Pass,
            Some(CharDecision::BeginBuffer { retro_chars }) => {
                let grabbed = self.take_burst_retro_prefix(retro_chars);
                self.paste_burst.begin_with_retro_grabbed(grabbed, now);
                self.paste_burst.append_char_to_buffer(ch, now);
                self.refresh_popups();
                KeyRoute::Handled(Exit::Running)
            }
            Some(CharDecision::BufferAppend) => {
                self.paste_burst.append_char_to_buffer(ch, now);
                KeyRoute::Handled(Exit::Running)
            }
        }
    }

    fn handle_burst_control_whitespace(
        &mut self,
        key: KeyEvent,
        ctrl_ch: char,
        now: Instant,
    ) -> KeyRoute {
        if self.paste_burst.append_control_char_if_active(ctrl_ch, now) {
            return KeyRoute::Handled(Exit::Running);
        }
        if self.has_inline_popup() && key.code == KeyCode::Tab {
            self.flush_and_clear_paste_burst();
            return KeyRoute::Pass;
        }
        let recent = self.paste_burst.recent_plain_char_count(now);
        if recent >= 2 {
            let grabbed = self.take_burst_retro_prefix(recent);
            self.paste_burst.begin_with_retro_grabbed(grabbed, now);
            self.paste_burst.append_control_char_if_active(ctrl_ch, now);
            self.refresh_popups();
            return KeyRoute::Handled(Exit::Running);
        }
        if key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && self
                .paste_burst
                .newline_should_insert_instead_of_submit(now)
        {
            self.composer.newline();
            self.paste_burst.extend_window(now);
            self.refresh_popups();
            return KeyRoute::Handled(Exit::Running);
        }
        self.flush_and_clear_paste_burst();
        KeyRoute::Pass
    }

    fn dispatch_composer_stage(&mut self, key: KeyEvent, now: Instant) -> Exit {
        let armed = self.armed.take();
        self.notice = None;
        if let KeyRoute::Handled(exit) = self.try_transient_composer_key(key) {
            return exit;
        }
        if let Some(exit) = self.dispatch_composer_key(key, armed, now) {
            return exit;
        }
        self.refresh_popups();
        if std::mem::take(&mut self.quit) {
            Exit::Quit
        } else {
            Exit::Running
        }
    }

    fn try_transient_composer_key(&mut self, key: KeyEvent) -> KeyRoute {
        if self.try_composer_jump(key) {
            return KeyRoute::Handled(Exit::Running);
        }
        if let Some(exit) = self.menu_key(&key) {
            self.refresh_menu();
            self.refresh_arg_menu();
            return KeyRoute::Handled(exit);
        }
        if let Some(exit) = self.arg_menu_key(&key) {
            self.refresh_arg_menu();
            return KeyRoute::Handled(exit);
        }
        if self.mention_key(&key).is_some() {
            self.refresh_arg_menu();
            return KeyRoute::Handled(Exit::Running);
        }
        if self.dismiss_help(key) {
            return KeyRoute::Handled(Exit::Running);
        }
        if is_ctrl_b(key) && self.background_foreground_work() {
            return KeyRoute::Handled(Exit::Running);
        }
        KeyRoute::Pass
    }

    fn try_composer_jump(&mut self, key: KeyEvent) -> bool {
        if let Some(forward) = self.jump.take()
            && let KeyCode::Char(target) = key.code
        {
            self.composer.jump(target, forward);
            self.refresh_mention();
            return true;
        }
        false
    }

    fn dismiss_help(&mut self, key: KeyEvent) -> bool {
        std::mem::take(&mut self.help) && matches!(key.code, KeyCode::Esc | KeyCode::Char('?'))
    }

    fn dispatch_composer_key(
        &mut self,
        key: KeyEvent,
        armed: Option<Armed>,
        now: Instant,
    ) -> Option<Exit> {
        match key.code {
            KeyCode::Char(ch) => self.dispatch_char_key(ch, key.modifiers, armed, now),
            KeyCode::Esc | KeyCode::Enter | KeyCode::Tab => {
                self.dispatch_submit_or_escape(key, armed, now);
                None
            }
            KeyCode::Backspace | KeyCode::Delete => {
                self.dispatch_delete_key(key);
                None
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => {
                self.dispatch_horizontal_nav(key);
                None
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                self.dispatch_vertical_nav(key);
                None
            }
            _ => None,
        }
    }

    fn dispatch_char_key(
        &mut self,
        ch: char,
        modifiers: KeyModifiers,
        armed: Option<Armed>,
        now: Instant,
    ) -> Option<Exit> {
        if modifiers.contains(KeyModifiers::CONTROL) {
            let alt = modifiers.contains(KeyModifiers::ALT);
            let shift = modifiers.contains(KeyModifiers::SHIFT);
            if is_ctrl_redo(ch, alt, shift) {
                self.composer.redo();
                return None;
            }
            return self.dispatch_ctrl_char(ch, alt, armed, now);
        }
        if modifiers.contains(KeyModifiers::ALT) {
            self.dispatch_alt_char(ch, modifiers.contains(KeyModifiers::SHIFT));
            return None;
        }
        if ch == '\x1f' {
            self.composer.undo();
            return None;
        }
        if ch == '?' && self.composer.is_empty() {
            self.help = true;
        } else {
            self.composer.insert(ch.encode_utf8(&mut [0; 4]));
        }
        None
    }

    fn dispatch_ctrl_char(
        &mut self,
        ch: char,
        alt: bool,
        armed: Option<Armed>,
        now: Instant,
    ) -> Option<Exit> {
        match ch {
            'c' => self.handle_ctrl_c(armed, now),
            'd' if self.composer.is_empty() => Some(Exit::Quit),
            'd' => {
                self.composer.delete_forward();
                None
            }
            'z' => Some(Exit::Suspend),
            ']' => {
                self.jump = Some(!alt);
                None
            }
            'o' => {
                self.pager = Some(Pager::default());
                None
            }
            't' => {
                self.toggle_thinking_notice();
                None
            }
            _ => {
                self.dispatch_ctrl_edit(ch);
                None
            }
        }
    }

    fn handle_ctrl_c(&mut self, armed: Option<Armed>, now: Instant) -> Option<Exit> {
        if !self.composer.is_empty() {
            self.composer.discard();
            self.browsing = None;
            None
        } else if self.running() {
            if !self.try_ignore_steer_interrupt(now) {
                self.interrupt();
            }
            None
        } else if armed == Some(Armed::Quit) {
            Some(Exit::Quit)
        } else {
            self.armed = Some(Armed::Quit);
            self.notice = Some("Press Ctrl+C again to quit".into());
            None
        }
    }

    fn toggle_thinking_notice(&mut self) {
        let shown = self.transcript.toggle_thinking();
        let text = if shown {
            "Thinking shown"
        } else {
            "Thinking hidden"
        };
        self.notice = Some(text.into());
    }

    fn dispatch_ctrl_edit(&mut self, ch: char) {
        if let Some((_, action)) = CTRL_EDIT_BINDINGS.iter().find(|(key, _)| *key == ch) {
            action(&mut self.composer);
        }
    }

    fn dispatch_alt_char(&mut self, ch: char, shift: bool) {
        match ch {
            'b' => self.composer.word_backward(),
            'f' => self.composer.word_forward(),
            'd' => self.composer.delete_word_forward(),
            'y' => self.composer.yank_pop(),
            's' => self.stash(),
            'Z' => self.composer.redo(),
            'z' if shift => self.composer.redo(),
            _ => {}
        }
    }

    fn dispatch_submit_or_escape(&mut self, key: KeyEvent, armed: Option<Armed>, now: Instant) {
        match key.code {
            KeyCode::Esc => self.escape(armed, now),
            KeyCode::Enter => self.enter_key(key),
            // Shell drafts run on Enter only.
            KeyCode::Tab if self.composer.text().trim_start().starts_with('!') => {}
            KeyCode::Tab => self.submit(InputDelivery::FollowUp),
            _ => {}
        }
    }

    fn dispatch_delete_key(&mut self, key: KeyEvent) {
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let alt_or_ctrl = alt || key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Backspace if alt_or_ctrl => self.composer.delete_word_backward(),
            KeyCode::Backspace => self.composer.backspace(),
            KeyCode::Delete if alt => self.composer.delete_word_forward(),
            KeyCode::Delete => self.composer.delete_forward(),
            _ => {}
        }
    }

    fn dispatch_horizontal_nav(&mut self, key: KeyEvent) {
        let alt_or_ctrl = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Left => self.dispatch_left_key(key.modifiers, alt_or_ctrl),
            KeyCode::Right if alt_or_ctrl => self.composer.word_forward(),
            KeyCode::Right => self.composer.right(),
            KeyCode::Home => self.composer.home(),
            KeyCode::End => self.composer.end(),
            _ => {}
        }
    }

    fn dispatch_left_key(&mut self, modifiers: KeyModifiers, alt_or_ctrl: bool) {
        if modifiers.contains(KeyModifiers::SHIFT) && !alt_or_ctrl {
            self.retract_newest();
        } else if alt_or_ctrl {
            self.composer.word_backward();
        } else {
            self.composer.left();
        }
    }

    fn dispatch_vertical_nav(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up if key.modifiers.contains(KeyModifiers::ALT) => self.retract_newest(),
            KeyCode::Up => self.up(),
            KeyCode::Down => self.down(),
            KeyCode::PageUp | KeyCode::PageDown => {
                let width = self.content_width();
                for _ in 0..self.composer_rows() {
                    self.composer.vertical(width, key.code == KeyCode::PageUp);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::Options;
    use crate::palette::ColorLevel;
    use crate::theme::Theme;
    use tiechui_protocol::*;

    pub(in crate::app) fn test_app() -> App {
        let mut app = App::new(
            Theme::fixture(ColorLevel::TrueColor, false),
            80,
            Options::default(),
        );
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::ThreadStarted {
                thread: Thread {
                    id: ThreadId("t1".into()),
                    epoch: SessionEpoch(0),
                    turns: vec![],
                },
                replay: false,
            },
        });
        app
    }

    fn release(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release)
    }

    fn side_view() -> BtwView {
        BtwView {
            id: "side-1".into(),
            model: ModelInfo {
                provider: "fixture".into(),
                id: "m".into(),
                context_window: 1000,
                reasoning: false,
                runtime_options: None,
                thinking_levels: vec![ThinkingLevel::Off],
            },
            thinking: ThinkingLevel::Off,
            messages: vec![],
            busy: false,
            context: None,
            total: TokenUsage::default(),
            notice: None,
        }
    }

    fn open_side(app: &mut App) {
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::Extension {
                name: BTW_EVENT.into(),
                data: serde_json::to_value(BtwEvent::Update {
                    view: side_view(),
                    open: true,
                })
                .unwrap(),
            },
        });
    }

    fn request_approval(app: &mut App, id: &str) {
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::ApprovalRequested {
                turn_id: None,
                approval_id: ApprovalId(id.into()),
                request: ApprovalRequest::Permission {
                    actor: None,
                    call_id: "call-1".into(),
                    tool: "bash".into(),
                    arguments: serde_json::json!({"command": "echo hi"}),
                    surface: "bash".into(),
                    values: vec!["echo hi".into()],
                    matched_pattern: None,
                    origin: "fixture".into(),
                    session_patterns: vec![],
                    preview: None,
                    reason: None,
                },
            },
        });
    }

    #[test]
    fn key_inner_filters_release_events_uniformly_before_all_panels() {
        let mut app = test_app();
        let now = Instant::now();

        app.theme_picker = Some(crate::theme_picker::ThemePicker::new(
            crate::theme_picker::catalog(None),
            &app.theme_name,
            &app.theme,
        ));
        assert_eq!(app.key_inner(release(KeyCode::Esc), now), Exit::Running);
        assert!(app.theme_picker.is_some());
        app.theme_picker = None;

        app.agents = Some(crate::subagents::Panel::new(vec![]));
        app.agents_visible = true;
        assert_eq!(app.key_inner(release(KeyCode::Esc), now), Exit::Running);
        assert!(app.agents_visible);
        app.agents_visible = false;

        app.shells = Some(crate::shells::Panel::new(ShellsView {
            revision: 1,
            tasks: vec![],
            open: true,
            detail: None,
        }));
        app.shells_visible = true;
        assert_eq!(app.key_inner(release(KeyCode::Esc), now), Exit::Running);
        assert!(app.shells_visible);
        assert!(app.take_submissions().is_empty());
        app.shells_visible = false;

        assert_eq!(
            app.key_inner(release(KeyCode::Char('x')), now),
            Exit::Running
        );
        assert!(app.composer.is_empty());
    }

    #[test]
    fn panel_coexistence_rules_and_priority_order_are_explicit() {
        assert!(PanelSlot::Side.coexists_with(PanelSlot::Prompt));
        assert!(PanelSlot::Agents.coexists_with(PanelSlot::Prompt));
        assert!(PanelSlot::Shells.coexists_with(PanelSlot::Prompt));
        assert!(PanelSlot::Prompt.coexists_with(PanelSlot::Context));
        assert!(!PanelSlot::Side.coexists_with(PanelSlot::Agents));
        assert!(!PanelSlot::ThemePicker.coexists_with(PanelSlot::Prompt));
        assert!(!PanelSlot::Prompt.coexists_with(PanelSlot::Prompt));

        let mut app = test_app();
        open_side(&mut app);
        request_approval(&mut app, "appr-1");
        assert_eq!(app.active_panel(), Some(PanelSlot::Side));
        assert!(app.waiting_prompt_behind(PanelSlot::Side));
        assert!(!app.can_open_fullscreen_panel());

        app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
        assert_eq!(app.active_panel(), Some(PanelSlot::Prompt));
        app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
        assert_eq!(app.active_panel(), Some(PanelSlot::Prompt));

        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
        assert!(ops.iter().any(|op| matches!(
            op,
            Op::ApprovalResponse { approval_id, .. } if approval_id.0 == "appr-1"
        )));
        assert_eq!(app.active_panel(), None);
    }

    #[test]
    fn theme_picker_preempts_coexisting_panels_and_restores_on_esc() {
        let mut app = test_app();
        open_side(&mut app);
        app.theme_picker = Some(crate::theme_picker::ThemePicker::new(
            crate::theme_picker::catalog(None),
            &app.theme_name,
            &app.theme,
        ));
        assert_eq!(app.active_panel(), Some(PanelSlot::ThemePicker));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.theme_picker.is_none());
        assert_eq!(app.active_panel(), Some(PanelSlot::Side));
    }

    #[test]
    fn esc_priority_follows_panel_viewport_menu_running_and_draft_order() {
        let mut app = test_app();
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::TurnStarted {
                turn: Turn {
                    id: TurnId("turn-1".into()),
                    status: TurnStatus::InProgress,
                    items: vec![],
                    started_at: 0,
                    ended_at: None,
                    error: None,
                    model: None,
                },
            },
        });
        app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(app.menu.is_some());
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.menu.is_none());
        assert!(app.take_submissions().is_empty());

        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
        assert!(ops.iter().any(|op| matches!(op, Op::Interrupt { .. })));
    }

    #[test]
    fn session_switch_clears_session_scoped_panels_cleanly() {
        let mut app = test_app();
        open_side(&mut app);
        request_approval(&mut app, "appr-2");
        app.pager = Some(Pager::default());
        app.agents = Some(crate::subagents::Panel::new(vec![]));
        app.agents_visible = true;
        app.shells = Some(crate::shells::Panel::new(ShellsView {
            revision: 1,
            tasks: vec![],
            open: false,
            detail: None,
        }));
        app.shells_visible = true;
        app.switch = Some(Target::New);

        let (target, epoch) = app.take_switch().expect("switch target");
        assert_eq!(target, Target::New);
        assert_eq!(epoch, SessionEpoch(1));
        assert_eq!(app.active_panel(), None);
        assert!(!app.context_open());
        assert!(app.side.is_none());
        assert!(app.prompt.is_none());
    }

    fn scrolled_app(prefix: &str) -> App {
        let mut app = test_app();
        app.resize(80, 16);
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::ItemCompleted {
                turn_id: TurnId("turn-1".into()),
                item: Item::Known(KnownItem::AssistantMessage {
                    id: ItemId("m1".into()),
                    text: (0..40).map(|n| format!("{prefix}_{n:02}\n")).collect(),
                }),
            },
        });
        app.main_frame();
        app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert!(!app.main_view.following());
        app
    }

    #[test]
    fn empty_plain_enter_does_not_follow_during_double_esc_countdown() {
        let mut app = scrolled_app("LINE");
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::CommandsUpdated {
                commands: vec![CommandInfo {
                    name: "rewind".into(),
                    description: "Rewind".into(),
                    argument_hint: None,
                    kind: Default::default(),
                }],
            },
        });

        let now = Instant::now();
        assert!(!app.composer.escape(now));
        assert!(app.escape_pending());

        app.key_at(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            now + std::time::Duration::from_millis(100),
        );
        assert!(!app.escape_pending());
        assert!(!app.main_view.following());

        app.key_at(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            now + std::time::Duration::from_millis(150),
        );
        assert!(app.main_view.following());
    }

    #[test]
    fn esc_while_scrolled_away_does_not_interrupt_idle_goal() {
        let mut app = scrolled_app("GOAL");
        app.goal_status = Some("Goal running".into());

        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.main_view.following());
        assert!(app.take_submissions().is_empty());

        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            app.take_submissions()
                .iter()
                .any(|submission| matches!(submission.op, Op::InterruptIdle))
        );
    }

    fn fast_chars(app: &mut App, text: &str, start: Instant) -> Instant {
        let mut at = start;
        for ch in text.chars() {
            app.key_at(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), at);
            at += std::time::Duration::from_millis(1);
        }
        at
    }

    fn frame_text(app: &mut App) -> String {
        app.main_frame()
            .0
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn unbracketed_multiline_paste_while_scrolled_away_keeps_newline_and_stays_scrolled() {
        let mut app = scrolled_app("PASTE");
        let t0 = Instant::now();
        let after_abc = fast_chars(&mut app, "abc", t0);
        assert!(app.composer.is_empty());
        assert!(app.has_pending_paste_burst());

        app.key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), after_abc);
        assert!(!app.main_view.following());
        let after_def = fast_chars(
            &mut app,
            "def",
            after_abc + std::time::Duration::from_millis(1),
        );
        assert!(!app.main_view.following());
        assert!(app.take_submissions().is_empty());

        let flush_at = after_def + crate::paste_burst::PasteBurst::recommended_active_flush_delay();
        assert!(app.flush_paste_burst(flush_at));
        assert!(!app.main_view.following());
        assert_eq!(app.composer.text(), "abc\ndef");

        app.composer.clear();
        app.paste_burst.extend_window(flush_at);
        app.key_at(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            flush_at + std::time::Duration::from_millis(10),
        );
        assert!(!app.main_view.following());
        assert_eq!(app.composer.text(), "\n");
    }

    #[test]
    fn viewport_jump_shortcuts_flush_pending_paste_burst() {
        let mut app = scrolled_app("JUMP");
        let t0 = Instant::now();
        let after_abc = fast_chars(&mut app, "abc", t0);
        assert!(app.has_pending_paste_burst());

        app.key_at(
            KeyEvent::new(KeyCode::Char('<'), KeyModifiers::ALT),
            after_abc,
        );
        assert!(!app.has_pending_paste_burst());
        assert_eq!(app.composer.text(), "abc");
        assert!(!app.main_view.following());

        app.composer.clear();
        let t1 = t0 + std::time::Duration::from_secs(1);
        let after_xyz = fast_chars(&mut app, "xyz", t1);
        assert!(app.has_pending_paste_burst());

        app.key_at(
            KeyEvent::new(KeyCode::Char('>'), KeyModifiers::ALT),
            after_xyz,
        );
        assert!(!app.has_pending_paste_burst());
        assert_eq!(app.composer.text(), "xyz");
        assert!(app.main_view.following());
    }

    #[test]
    fn arg_menu_and_resource_picker_hide_follow_pill_and_esc_closes_popup_without_following() {
        let mut app = scrolled_app("POPUP");
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::CommandsUpdated {
                commands: vec![CommandInfo {
                    name: "permissions".into(),
                    description: "Permissions".into(),
                    argument_hint: None,
                    kind: Default::default(),
                }],
            },
        });
        let mut at = Instant::now();
        for ch in "/permissions ".chars() {
            at += std::time::Duration::from_millis(50);
            app.key_at(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), at);
        }
        assert!(app.arg_menu.is_some());
        assert!(!app.follow_pill_visible());
        assert!(!frame_text(&mut app).contains("Back to bottom"));

        app.key_at(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            at + std::time::Duration::from_millis(50),
        );
        assert!(app.arg_menu.is_none());
        assert!(!app.main_view.following());
        assert!(app.follow_pill_visible());

        app.composer.clear();
        app.resource_picker = Some((app.composer.draft(), ResourceKind::Skill));
        app.mention = None;
        assert!(app.has_inline_popup());
        assert!(!app.follow_pill_visible());
        assert!(!frame_text(&mut app).contains("Back to bottom"));

        app.key_at(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            at + std::time::Duration::from_millis(100),
        );
        assert!(app.resource_picker.is_none());
        assert!(!app.main_view.following());
        assert!(app.follow_pill_visible());

        let frame = app.main_frame().0;
        let pill_row = frame
            .iter()
            .position(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .contains("Back to bottom")
            })
            .expect("follow pill visible before burst");
        let t2 = at + std::time::Duration::from_secs(1);
        let after_slash = fast_chars(&mut app, "/per", t2);
        let flush_at =
            after_slash + crate::paste_burst::PasteBurst::recommended_active_flush_delay();
        assert!(app.flush_paste_burst(flush_at));
        assert!(app.menu.is_some());
        assert!(!app.follow_pill_visible());
        let click = |kind| crossterm::event::MouseEvent {
            kind,
            column: 40,
            row: pill_row as u16,
            modifiers: KeyModifiers::NONE,
        };
        app.mouse(click(crossterm::event::MouseEventKind::Down(
            crossterm::event::MouseButton::Left,
        )));
        app.mouse(click(crossterm::event::MouseEventKind::Up(
            crossterm::event::MouseButton::Left,
        )));
        assert!(!app.main_view.following());
    }

    #[test]
    fn esc_back_to_bottom_preserves_steer_interrupt_guard_and_idle_goal() {
        let mut app = scrolled_app("STEER");
        let t0 = Instant::now();
        app.event_at(
            Event {
                submission_id: None,
                thread_id: ThreadId("t1".into()),
                epoch: SessionEpoch(0),
                event: EventKind::TurnStarted {
                    turn: Turn {
                        id: TurnId("turn-1".into()),
                        status: TurnStatus::InProgress,
                        items: vec![],
                        started_at: 0,
                        ended_at: None,
                        error: None,
                        model: None,
                    },
                },
            },
            t0,
        );
        app.goal_status = Some("Goal running".into());
        app.event_at(
            Event {
                submission_id: None,
                thread_id: ThreadId("t1".into()),
                epoch: SessionEpoch(0),
                event: EventKind::QueueUpdated {
                    paused: false,
                    steering: vec![QueuedInput {
                        message_id: MessageId("q-s1".into()),
                        state: tiechui_protocol::QueuedInputState::Queued,
                        failure: None,
                        target: tiechui_protocol::QueueTarget {
                            runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
                            provider: "fixture".into(),
                            model: "alpha".into(),
                            thinking: Some(ThinkingLevel::Off),
                            runtime_options: Default::default(),
                        },
                        submission_id: SubmissionId("s1".into()),
                        content: vec![InputContent::Text {
                            text: "redirect".into(),
                        }],
                        client_id: None,
                    }],
                    follow_up: vec![],
                },
            },
            t0 + std::time::Duration::from_millis(10),
        );
        app.event_at(
            Event {
                submission_id: None,
                thread_id: ThreadId("t1".into()),
                epoch: SessionEpoch(0),
                event: EventKind::QueueUpdated {
                    paused: false,
                    steering: vec![],
                    follow_up: vec![],
                },
            },
            t0 + std::time::Duration::from_millis(20),
        );
        assert!(app.steer_interrupt_guard_active(t0 + std::time::Duration::from_millis(30)));
        assert!(!app.main_view.following());

        app.key_at(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            t0 + std::time::Duration::from_millis(30),
        );
        assert!(app.main_view.following());
        assert!(app.take_submissions().is_empty());
        assert!(
            app.steer_interrupt_guard_active(t0 + std::time::Duration::from_millis(40)),
            "Esc back to bottom must not consume steer interrupt guard"
        );

        app.key_at(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            t0 + std::time::Duration::from_millis(40),
        );
        assert!(app.take_submissions().is_empty());
        assert_eq!(
            app.notice.as_deref(),
            Some("Message received. Ignored one interrupt.")
        );

        app.key_at(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            t0 + std::time::Duration::from_millis(60),
        );
        let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
        assert!(ops.iter().any(|op| matches!(op, Op::InterruptIdle)));
        assert!(ops.iter().any(|op| matches!(op, Op::Interrupt { .. })));
    }

    #[test]
    fn viewport_scroll_and_jump_clear_pending_composer_jump_mode() {
        let mut app = scrolled_app("CLEARJMP");
        app.composer.insert("alpha");
        app.composer.home();

        for (scroll_key, inserted) in [
            (KeyEvent::new(KeyCode::Char('<'), KeyModifiers::ALT), 'x'),
            (KeyEvent::new(KeyCode::Char('>'), KeyModifiers::ALT), 'y'),
            (KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), 'z'),
            (KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), 'w'),
        ] {
            let before = app.composer.text().to_owned();
            app.key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL));
            assert!(app.jump.is_some());
            app.key(scroll_key);
            assert!(
                app.jump.is_none(),
                "scroll key {scroll_key:?} must clear pending Ctrl+] jump state"
            );
            app.key(KeyEvent::new(KeyCode::Char(inserted), KeyModifiers::NONE));
            assert!(
                app.composer.text().len() == before.len() + 1
                    && app.composer.text().contains(inserted),
                "char {inserted:?} after {scroll_key:?} must not be swallowed by Ctrl+]"
            );
        }
    }

    #[test]
    fn selection_reaching_frozen_bottom_preserves_unseen_activity() {
        let mut app = scrolled_app("FROZEN");
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::ItemCompleted {
                turn_id: TurnId("turn-2".into()),
                item: Item::Known(KnownItem::AssistantMessage {
                    id: ItemId("m2".into()),
                    text: "LATE_UNSEEN_LINE\n".into(),
                }),
            },
        });
        assert!(frame_text(&mut app).contains("New activity · ↓ Back to bottom · esc"));

        let mouse = |kind, column, row| crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.mouse(mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            2,
            1,
        ));
        app.mouse(mouse(
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            8,
            1,
        ));
        app.mouse(mouse(
            crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            8,
            1,
        ));
        assert!(app.selection.active());

        app.key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        assert!(app.main_view.following());
        app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert!(!app.main_view.following());
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.selection.active());
        assert!(!app.main_view.following());

        let after = frame_text(&mut app);
        assert!(
            after.contains("New activity · ↓ Back to bottom · esc"),
            "expected unseen activity preserved after selection: {after}"
        );
    }
}
