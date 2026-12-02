use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tiechui_protocol::{InputDelivery, Op};

use super::{App, Armed, BURST_GAP, Exit};
use crate::Target;
use crate::composer::Composer;
use crate::pager::Pager;
use crate::prompt;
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

const CTRL_EDIT_BINDINGS: [(char, ComposerEdit); 12] = [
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

    pub(super) fn has_modal_overlay(&self) -> bool {
        PANEL_RULES.iter().any(|rule| (rule.is_flag_set)(self))
            || self.help
            || self.menu.is_some()
            || self.mention.is_some()
            || self.resource_picker.is_some()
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
    ) -> bool {
        if modal || selecting || self.goal_status.is_none() {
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
            return (rule.dispatch)(self, key, now);
        }
        if let KeyRoute::Handled(exit) = self.try_viewport_or_panel_shortcut(key, escape_pending) {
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
        let Some((approval_id, prompt)) = &mut self.prompt else {
            return Exit::Running;
        };
        let (decision, interrupt) = match prompt.key(key) {
            prompt::Outcome::Open => return Exit::Running,
            prompt::Outcome::Answer(decision) => (decision, false),
            prompt::Outcome::Interrupt(decision) => (decision, true),
        };
        let approval_id = approval_id.clone();
        self.close_prompt(now);
        self.send(Op::ApprovalResponse {
            approval_id,
            decision,
        });
        if interrupt && let Some(turn_id) = self.turn.clone() {
            self.send(Op::Interrupt { turn_id });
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

    fn try_viewport_or_panel_shortcut(&mut self, key: KeyEvent, escape_pending: bool) -> KeyRoute {
        if self.try_main_view_scroll_key(key, escape_pending)
            || self.try_open_subagents_shortcut(key)
        {
            return KeyRoute::Handled(Exit::Running);
        }
        if self.side.is_some() && crate::btw::switch_key(key) {
            self.side_visible = true;
            return KeyRoute::Handled(Exit::Running);
        }
        KeyRoute::Pass
    }

    fn main_view_scroll_blocked(&self) -> bool {
        !self.fullscreen
            || self.menu.is_some()
            || self.mention.is_some()
            || self.resource_picker.is_some()
    }

    fn apply_main_view_jump(&mut self, jump: ViewportJump) {
        self.armed = None;
        match jump {
            ViewportJump::Top => self.main_view.scroll(isize::MIN),
            ViewportJump::Bottom => self.follow_main_view(),
        }
    }

    fn can_follow_with_key(&self, key: KeyEvent, escape_pending: bool) -> bool {
        if self.help || self.main_view.following() {
            return false;
        }
        key.code == KeyCode::Esc
            || (key.code == KeyCode::Enter
                && key.modifiers.is_empty()
                && !escape_pending
                && self.composer.is_empty())
    }

    fn try_main_view_scroll_key(&mut self, key: KeyEvent, escape_pending: bool) -> bool {
        if self.main_view_scroll_blocked() {
            return false;
        }
        if let Some(jump) = viewport_jump_key(key) {
            self.apply_main_view_jump(jump);
            return true;
        }
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.armed = None;
            self.main_view.key(key);
            return true;
        }
        if self.can_follow_with_key(key, escape_pending) {
            self.armed = None;
            self.follow_main_view();
            return true;
        }
        false
    }

    fn try_open_subagents_shortcut(&mut self, key: KeyEvent) -> bool {
        if self.composer.is_empty()
            && key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Left | KeyCode::Right)
            && self.commands.iter().any(|c| c.info.name == "subagents")
        {
            self.send(Op::RunCommand {
                name: "subagents".into(),
                arguments: String::new(),
            });
            return true;
        }
        false
    }

    fn try_burst_key(&mut self, key: KeyEvent, now: Instant) -> KeyRoute {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let bursting = self
            .burst
            .is_some_and(|(last, count)| count >= 2 && now.duration_since(last) < BURST_GAP);
        if plain && matches!(key.code, KeyCode::Char(_)) {
            self.record_burst_char(now);
            return KeyRoute::Pass;
        }
        if bursting && plain && matches!(key.code, KeyCode::Enter | KeyCode::Tab) {
            self.apply_burst_whitespace(key.code, now);
            return KeyRoute::Handled(Exit::Running);
        }
        self.burst = None;
        KeyRoute::Pass
    }

    fn record_burst_char(&mut self, now: Instant) {
        self.burst = Some(match self.burst {
            Some((last, count)) if now.duration_since(last) < BURST_GAP => (now, count + 1),
            _ => (now, 1),
        });
    }

    fn apply_burst_whitespace(&mut self, code: KeyCode, now: Instant) {
        // Inside an unbracketed paste these are text, never submission or queueing.
        self.burst = self.burst.map(|(_, count)| (now, count));
        if code == KeyCode::Enter {
            self.composer.newline();
        } else {
            self.composer.insert("    ");
        }
        self.refresh_mention();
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
        self.refresh_mention();
        self.refresh_menu();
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
            return KeyRoute::Handled(exit);
        }
        if self.mention_key(&key).is_some() {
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
            KeyCode::Char(ch) => self.dispatch_char_key(ch, key.modifiers, armed),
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
    ) -> Option<Exit> {
        if modifiers.contains(KeyModifiers::CONTROL) {
            return self.dispatch_ctrl_char(ch, modifiers.contains(KeyModifiers::ALT), armed);
        }
        if modifiers.contains(KeyModifiers::ALT) {
            self.dispatch_alt_char(ch);
            return None;
        }
        if ch == '?' && self.composer.is_empty() {
            self.help = true;
        } else {
            self.composer.insert(ch.encode_utf8(&mut [0; 4]));
        }
        None
    }

    fn dispatch_ctrl_char(&mut self, ch: char, alt: bool, armed: Option<Armed>) -> Option<Exit> {
        match ch {
            'c' => self.handle_ctrl_c(armed),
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

    fn handle_ctrl_c(&mut self, armed: Option<Armed>) -> Option<Exit> {
        if !self.composer.is_empty() {
            self.composer.clear();
            self.browsing = None;
            None
        } else if self.running() {
            self.interrupt();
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

    fn dispatch_alt_char(&mut self, ch: char) {
        match ch {
            'b' => self.composer.word_backward(),
            'f' => self.composer.word_forward(),
            'd' => self.composer.delete_word_forward(),
            'y' => self.composer.yank_pop(),
            's' => self.stash(),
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
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::Options;
    use crate::palette::ColorLevel;
    use crate::theme::Theme;
    use tiechui_protocol::*;

    fn test_app() -> App {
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

    #[test]
    fn empty_plain_enter_does_not_follow_during_double_esc_countdown() {
        let mut app = test_app();
        app.resize(80, 16);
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
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::ItemCompleted {
                turn_id: TurnId("turn-1".into()),
                item: Item::Known(KnownItem::AssistantMessage {
                    id: ItemId("m1".into()),
                    text: (0..40).map(|n| format!("LINE_{n:02}\n")).collect(),
                }),
            },
        });
        app.main_frame();
        app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert!(!app.main_view.following());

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
        let mut app = test_app();
        app.resize(80, 16);
        app.goal_status = Some("Goal running".into());
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            event: EventKind::ItemCompleted {
                turn_id: TurnId("turn-1".into()),
                item: Item::Known(KnownItem::AssistantMessage {
                    id: ItemId("m1".into()),
                    text: (0..40).map(|n| format!("GOAL_{n:02}\n")).collect(),
                }),
            },
        });
        app.main_frame();
        app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert!(!app.main_view.following());

        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.main_view.following());
        assert!(app.take_submissions().is_empty());

        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
        assert!(ops.iter().any(|op| matches!(op, Op::InterruptIdle)));
    }
}
