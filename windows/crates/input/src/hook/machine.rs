//! Platform-independent shortcut state machine (a port of the Mac
//! `HotkeyMonitor` semantics, extended for Windows key shortcuts).
//!
//! Input: normalized key edges (see `keys::normalize`) with timestamps and
//! timer ticks. Output: [`HotkeyEvent`]s, a recorded shortcut, and per key
//! edge whether the hook must swallow it. Nothing here touches Win32, so every
//! sequence is unit-tested with synthetic input.

use std::collections::BTreeSet;
use std::time::Instant;

use whisprgo_core::hotkey::{
    DoubleTapGate, HotkeyAction, HotkeyConfiguration, HotkeyShortcut,
    MODIFIER_CHORD_DISAMBIGUATION, Modifier, ModifierRequirement, Side, vk,
};

use super::{HotkeyEvent, RecordedShortcut};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ActionSet(u8);

impl ActionSet {
    const EMPTY: Self = Self(0);

    fn bit(action: HotkeyAction) -> u8 {
        match action {
            HotkeyAction::PushToTalk => 1,
            HotkeyAction::ToggleDictation => 2,
            HotkeyAction::ToggleMode => 4,
            HotkeyAction::CycleProfile => 8,
            HotkeyAction::PasteLast => 16,
        }
    }

    fn contains(self, action: HotkeyAction) -> bool {
        self.0 & Self::bit(action) != 0
    }

    fn insert(&mut self, action: HotkeyAction) {
        self.0 |= Self::bit(action);
    }

    fn remove(&mut self, action: HotkeyAction) {
        self.0 &= !Self::bit(action);
    }

    fn minus(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn iter(self) -> impl Iterator<Item = HotkeyAction> {
        HotkeyAction::ALL
            .into_iter()
            .filter(move |action| self.contains(*action))
    }
}

const CONTROL: u8 = 1;
const ALT: u8 = 2;
const SHIFT: u8 = 4;
const WIN: u8 = 8;

fn kind_bit(modifier: Modifier) -> u8 {
    match modifier {
        Modifier::Control => CONTROL,
        Modifier::Alt => ALT,
        Modifier::Shift => SHIFT,
        Modifier::Win => WIN,
    }
}

fn kinds(modifiers: &[Modifier]) -> u8 {
    modifiers.iter().fold(0, |mask, m| mask | kind_bit(*m))
}

fn modifiers_of(mask: u8) -> Vec<Modifier> {
    Modifier::ALL
        .into_iter()
        .filter(|m| mask & kind_bit(*m) != 0)
        .collect()
}

/// Physical key state, tracked from the hook's own events.
#[derive(Debug, Default)]
struct Physical {
    /// Sided modifier VKs currently held.
    modifiers: BTreeSet<u16>,
    /// Non-modifier keys currently held (for auto-repeat detection).
    keys: BTreeSet<u16>,
}

impl Physical {
    fn held_kinds(&self) -> u8 {
        self.modifiers
            .iter()
            .filter_map(|code| Modifier::from_vk(*code))
            .fold(0, |mask, (m, _)| mask | kind_bit(m))
    }

    fn sided(&self) -> BTreeSet<(Modifier, Side)> {
        self.modifiers
            .iter()
            .filter_map(|code| Modifier::from_vk(*code))
            .collect()
    }

    fn chord_matches(&self, shortcut: &HotkeyShortcut) -> bool {
        let HotkeyShortcut::ModifierChord { requirements } = shortcut else {
            return false;
        };
        if requirements.is_empty() {
            return false;
        }
        let required = requirements
            .iter()
            .fold(0, |mask, r| mask | kind_bit(r.modifier));
        if required != self.held_kinds() {
            return false;
        }
        requirements.iter().all(|requirement| {
            let (left, right) = requirement.modifier.vks();
            let left = self.modifiers.contains(&left);
            let right = self.modifiers.contains(&right);
            match requirement.side {
                Side::Any => left || right,
                // A sided requirement needs exactly that side, so typing a
                // capital with Left Shift never counts as a Right Shift tap.
                Side::Left => left && !right,
                Side::Right => right && !left,
            }
        })
    }
}

fn key_matches(shortcut: &HotkeyShortcut, code: u16, held: u8) -> bool {
    matches!(shortcut, HotkeyShortcut::Key { vk, modifiers } if *vk == code && kinds(modifiers) == held)
}

fn uses_mouse(shortcut: &HotkeyShortcut) -> bool {
    matches!(shortcut, HotkeyShortcut::Key { vk, .. } if matches!(*vk, vk::MBUTTON | vk::XBUTTON1 | vk::XBUTTON2))
}

/// Captures one shortcut for Settings → Shortcuts (port of the Mac recorder).
#[derive(Debug, Default)]
struct Recorder {
    /// The largest set of sided modifiers held at once during this recording.
    captured: BTreeSet<(Modifier, Side)>,
}

#[derive(Debug)]
pub(crate) struct Engine {
    config: HotkeyConfiguration,
    physical: Physical,
    active_modifier_actions: ActionSet,
    release_candidates: ActionSet,
    /// Non-modifier keys whose key-down was swallowed; their repeats and
    /// key-up are swallowed too.
    suppressed: BTreeSet<u16>,
    /// Modifier keys whose key-down was swallowed (only while recording).
    swallowed_modifiers: BTreeSet<u16>,
    active_key_push_to_talk: Option<u16>,
    pending_push_to_talk: Option<Instant>,
    push_to_talk_active: bool,
    /// Set when a held chord already did something (fired an action, promoted
    /// or cancelled push-to-talk). Nothing else fires from modifiers until all
    /// modifiers are released.
    chord_consumed: bool,
    mode_switch_taps: DoubleTapGate,
    suspended: bool,
    recorder: Option<Recorder>,
    events: Vec<HotkeyEvent>,
    recorded: Option<RecordedShortcut>,
    mask_requested: bool,
}

impl Engine {
    pub(crate) fn new(config: HotkeyConfiguration) -> Self {
        Self {
            config,
            physical: Physical::default(),
            active_modifier_actions: ActionSet::EMPTY,
            release_candidates: ActionSet::EMPTY,
            suppressed: BTreeSet::new(),
            swallowed_modifiers: BTreeSet::new(),
            active_key_push_to_talk: None,
            pending_push_to_talk: None,
            push_to_talk_active: false,
            chord_consumed: false,
            mode_switch_taps: DoubleTapGate::default(),
            suspended: false,
            recorder: None,
            events: Vec::new(),
            recorded: None,
            mask_requested: false,
        }
    }

    // ---- inputs ---------------------------------------------------------

    /// Feeds one key edge. Returns true when the hook must swallow it.
    pub(crate) fn handle(&mut self, code: u16, down: bool, now: Instant) -> bool {
        if Modifier::from_vk(code).is_some() {
            self.handle_modifier(code, down, now)
        } else {
            self.handle_key(code, down)
        }
    }

    /// Fires the modifier push-to-talk once its disambiguation window passed.
    pub(crate) fn tick(&mut self, now: Instant) {
        let Some(deadline) = self.pending_push_to_talk else {
            return;
        };
        if now < deadline {
            return;
        }
        self.pending_push_to_talk = None;
        if !self.chord_consumed
            && !self.suspended
            && self.recorder.is_none()
            && self
                .active_modifier_actions
                .contains(HotkeyAction::PushToTalk)
        {
            self.request_mask_if_menu_modifier_held();
            self.begin_push_to_talk();
        }
    }

    /// When the next [`tick`](Self::tick) is due.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending_push_to_talk
    }

    pub(crate) fn update(&mut self, config: HotkeyConfiguration) {
        self.config = config;
        self.reset();
    }

    pub(crate) fn set_suspended(&mut self, suspended: bool) {
        if self.suspended != suspended {
            self.suspended = suspended;
            self.reset();
        }
    }

    pub(crate) fn begin_recording(&mut self) {
        self.recorder = Some(Recorder::default());
        self.reset();
    }

    /// Ends an active recording with `Cancelled`. Returns whether one was active.
    pub(crate) fn cancel_recording(&mut self) -> bool {
        if self.recorder.take().is_none() {
            return false;
        }
        self.recorded = Some(RecordedShortcut::Cancelled);
        self.reset();
        true
    }

    /// Drops modifiers the hook still believes are held although the system
    /// reports them released (a key-up went to another desktop, for example
    /// the lock screen). Modifiers swallowed while recording are skipped
    /// because the system never saw them go down.
    pub(crate) fn release_stale_modifiers(&mut self, mut still_down: impl FnMut(u16) -> bool) {
        let stale: Vec<u16> = self
            .physical
            .modifiers
            .iter()
            .copied()
            .filter(|code| !self.swallowed_modifiers.contains(code) && !still_down(*code))
            .collect();
        if stale.is_empty() {
            return;
        }
        for code in stale {
            self.physical.modifiers.remove(&code);
        }
        self.reset();
    }

    // ---- outputs --------------------------------------------------------

    pub(crate) fn take_events(&mut self) -> Vec<HotkeyEvent> {
        std::mem::take(&mut self.events)
    }

    pub(crate) fn take_recorded(&mut self) -> Option<RecordedShortcut> {
        self.recorded.take()
    }

    /// Whether the hook should send the menu-mask key now.
    pub(crate) fn take_mask_request(&mut self) -> bool {
        std::mem::take(&mut self.mask_requested)
    }

    pub(crate) fn has_output(&self) -> bool {
        !self.events.is_empty() || self.recorded.is_some() || self.mask_requested
    }

    #[cfg(test)]
    pub(crate) fn is_recording(&self) -> bool {
        self.recorder.is_some()
    }

    /// Whether a mouse hook is needed (a shortcut uses a mouse button, or a
    /// recording may capture one).
    pub(crate) fn wants_mouse(&self) -> bool {
        self.recorder.is_some() || self.config.iter().any(|(_, shortcut)| uses_mouse(shortcut))
    }

    /// Number of swallowed shortcut keys that are still physically held.
    pub(crate) fn held_swallowed_keys(&self) -> usize {
        self.suppressed.len()
    }

    // ---- key handling -----------------------------------------------------

    fn handle_modifier(&mut self, code: u16, down: bool, now: Instant) -> bool {
        let previous_kinds = self.physical.held_kinds();
        if down {
            if !self.physical.modifiers.insert(code) {
                // Auto-repeat of a held modifier: no state change.
                return self.swallowed_modifiers.contains(&code);
            }
        } else if !self.physical.modifiers.remove(&code) {
            // Released a modifier that went down before the hook started.
            return self.swallowed_modifiers.remove(&code);
        }

        if self.recorder.is_some() {
            if down {
                self.swallowed_modifiers.insert(code);
            }
            let swallow = down || self.swallowed_modifiers.remove(&code);
            self.record_modifier_change();
            return swallow;
        }

        let swallow = !down && self.swallowed_modifiers.remove(&code);
        if self.suspended {
            return swallow;
        }
        self.modifier_changed(down, previous_kinds, now);
        swallow
    }

    fn modifier_changed(&mut self, changed_key_is_down: bool, previous_kinds: u8, now: Instant) {
        let previously_active = self.active_modifier_actions;
        let now_active = self.matching_modifier_actions();
        self.active_modifier_actions = now_active;

        // Windows addition: the toggle shortcut is a key shortcut such as
        // Ctrl + Numpad 0 and the key is already held for push-to-talk, so
        // pressing its modifiers completes the toggle chord.
        let held_kinds = self.physical.held_kinds();
        let key_toggle_completed =
            self.key_toggle_satisfied(held_kinds) && !self.key_toggle_satisfied(previous_kinds);

        // Extending a running hold into the toggle chord turns it into a
        // hands-free recording instead of cancelling and restarting.
        let promotes = self.push_to_talk_active
            && ((now_active.contains(HotkeyAction::ToggleDictation)
                && !previously_active.contains(HotkeyAction::ToggleDictation))
                || key_toggle_completed);

        let mut push_to_talk_interrupted = false;
        for action in previously_active.minus(now_active).iter() {
            if action == HotkeyAction::PushToTalk {
                if promotes {
                    self.promote_push_to_talk();
                } else {
                    let was_running = self.finish_modifier_push_to_talk(changed_key_is_down);
                    push_to_talk_interrupted = was_running && changed_key_is_down;
                }
                continue;
            }
            let should_fire = !changed_key_is_down
                && self.release_candidates.contains(action)
                && action.fires_modifier_shortcut_on_release();
            self.release_candidates.remove(action);
            if should_fire {
                if action.requires_double_tap(self.config.get(action))
                    && !self.mode_switch_taps.register_tap(now)
                {
                    continue;
                }
                self.consume_push_to_talk();
                self.perform(action);
            }
        }

        // Any other modifier pressed between taps breaks a double-tap.
        if changed_key_is_down && !now_active.contains(HotkeyAction::ToggleMode) {
            self.mode_switch_taps.reset();
        }

        let newly_active = now_active.minus(previously_active);
        for action in newly_active.iter() {
            if action == HotkeyAction::PushToTalk {
                self.schedule_modifier_push_to_talk(now);
            } else if action == HotkeyAction::ToggleDictation && self.push_to_talk_active {
                self.promote_push_to_talk();
            } else if self.chord_consumed {
                continue;
            } else if action.fires_modifier_shortcut_on_release() {
                self.release_candidates.insert(action);
            } else {
                self.consume_push_to_talk();
                self.perform(action);
            }
        }
        if promotes && self.push_to_talk_active {
            self.promote_push_to_talk();
        }
        if !newly_active.is_empty() {
            self.request_mask_if_menu_modifier_held();
        }
        // Another modifier broke a held push-to-talk chord (Ctrl, then Alt):
        // releasing that modifier again must not restart it.
        if push_to_talk_interrupted {
            self.chord_consumed = !self.physical.modifiers.is_empty();
        }

        if self.physical.modifiers.is_empty() {
            self.chord_consumed = false;
            self.release_candidates = self.release_candidates.intersect(now_active);
        }
    }

    fn handle_key(&mut self, code: u16, down: bool) -> bool {
        if !down {
            self.physical.keys.remove(&code);
            let swallow = self.suppressed.remove(&code);
            if self.active_key_push_to_talk == Some(code) {
                self.active_key_push_to_talk = None;
                self.end_push_to_talk(false);
            }
            return swallow;
        }

        if !self.physical.keys.insert(code) {
            // Auto-repeat: never re-fires; swallowed if the press was.
            return self.suppressed.contains(&code);
        }

        let held = self.physical.held_kinds();
        if self.recorder.is_some() {
            let result = if code == vk::ESCAPE && held == 0 {
                RecordedShortcut::Cancelled
            } else {
                RecordedShortcut::Shortcut(HotkeyShortcut::key(code, &modifiers_of(held)))
            };
            self.suppressed.insert(code);
            self.request_mask_if_menu_modifier_held();
            self.finish_recording(result);
            return true;
        }
        if self.suspended {
            self.suppressed.remove(&code);
            return false;
        }

        self.release_candidates = ActionSet::EMPTY;
        // Typing between taps (for example Shift for a capital) is not a double-tap.
        self.mode_switch_taps.reset();

        let action = HotkeyAction::ALL
            .into_iter()
            .find(|action| key_matches(self.config.get(*action), code, held));
        let Some(action) = action else {
            self.suppressed.remove(&code);
            self.interrupt_modifier_push_to_talk();
            return false;
        };

        self.suppressed.insert(code);
        self.request_mask_if_menu_modifier_held();
        match action {
            HotkeyAction::PushToTalk => {
                self.active_key_push_to_talk = Some(code);
                self.begin_push_to_talk();
            }
            HotkeyAction::ToggleDictation if self.push_to_talk_active => {
                self.promote_push_to_talk()
            }
            _ => {
                self.consume_push_to_talk();
                self.perform(action);
            }
        }
        true
    }

    fn record_modifier_change(&mut self) {
        let current = self.physical.sided();
        let Some(recorder) = self.recorder.as_mut() else {
            return;
        };
        if current.len() >= recorder.captured.len() {
            recorder.captured = current;
        }
        if self.physical.modifiers.is_empty() && !recorder.captured.is_empty() {
            let requirements: Vec<_> = recorder
                .captured
                .iter()
                .map(|(modifier, side)| ModifierRequirement::new(*modifier, *side))
                .collect();
            self.finish_recording(RecordedShortcut::Shortcut(HotkeyShortcut::modifier_chord(
                &requirements,
            )));
        }
    }

    fn finish_recording(&mut self, result: RecordedShortcut) {
        self.recorder = None;
        self.recorded = Some(result);
        self.reset();
    }

    // ---- matching -----------------------------------------------------------

    fn matching_modifier_actions(&self) -> ActionSet {
        let mut set = ActionSet::EMPTY;
        for (action, shortcut) in self.config.iter() {
            if self.physical.chord_matches(shortcut) {
                set.insert(action);
            }
        }
        set
    }

    fn key_toggle_satisfied(&self, held_kinds: u8) -> bool {
        match &self.config.toggle_dictation {
            HotkeyShortcut::Key { vk, modifiers } => {
                self.physical.keys.contains(vk)
                    && self.suppressed.contains(vk)
                    && kinds(modifiers) == held_kinds
            }
            HotkeyShortcut::ModifierChord { .. } => false,
        }
    }

    fn request_mask_if_menu_modifier_held(&mut self) {
        if self.physical.held_kinds() & (ALT | WIN) != 0 {
            self.mask_requested = true;
        }
    }

    // ---- push-to-talk ----------------------------------------------------

    fn schedule_modifier_push_to_talk(&mut self, now: Instant) {
        if self.chord_consumed {
            return;
        }
        // Modifier chords arrive as separate key events. This brief grace
        // period prevents a shorter chord from activating on the way to a
        // longer configured shortcut.
        self.pending_push_to_talk = Some(now + MODIFIER_CHORD_DISAMBIGUATION);
    }

    /// Returns whether push-to-talk was pending or running.
    fn finish_modifier_push_to_talk(&mut self, cancelled: bool) -> bool {
        let was_running = self.pending_push_to_talk.take().is_some() || self.push_to_talk_active;
        if self.push_to_talk_active {
            self.end_push_to_talk(cancelled || self.chord_consumed);
        }
        was_running
    }

    /// Another key typed into a held modifier-only push-to-talk chord (such
    /// as Ctrl + C while Ctrl is the push-to-talk chord) means the user is
    /// using an ordinary shortcut: discard the recording.
    fn interrupt_modifier_push_to_talk(&mut self) {
        if !self.config.push_to_talk.is_modifier_chord() {
            return;
        }
        let modifier_push_to_talk_running =
            self.push_to_talk_active && self.active_key_push_to_talk.is_none();
        if self.pending_push_to_talk.is_none() && !modifier_push_to_talk_running {
            return;
        }
        self.pending_push_to_talk = None;
        self.chord_consumed = true;
        self.end_push_to_talk(true);
    }

    fn begin_push_to_talk(&mut self) {
        self.pending_push_to_talk = None;
        if self.push_to_talk_active {
            return;
        }
        self.push_to_talk_active = true;
        self.events.push(HotkeyEvent::PushToTalkBegan);
    }

    fn end_push_to_talk(&mut self, cancelled: bool) {
        if !self.push_to_talk_active {
            return;
        }
        self.push_to_talk_active = false;
        self.active_key_push_to_talk = None;
        self.events.push(if cancelled {
            HotkeyEvent::PushToTalkCancelled
        } else {
            HotkeyEvent::PushToTalkEnded
        });
    }

    fn promote_push_to_talk(&mut self) {
        self.chord_consumed = !self.physical.modifiers.is_empty();
        self.pending_push_to_talk = None;
        self.active_key_push_to_talk = None;
        if !self.push_to_talk_active {
            return;
        }
        self.push_to_talk_active = false;
        self.events.push(HotkeyEvent::PushToTalkPromoted);
    }

    fn consume_push_to_talk(&mut self) {
        self.chord_consumed = !self.physical.modifiers.is_empty();
        self.pending_push_to_talk = None;
        self.end_push_to_talk(true);
    }

    fn perform(&mut self, action: HotkeyAction) {
        let event = match action {
            HotkeyAction::PushToTalk => return,
            HotkeyAction::ToggleDictation => HotkeyEvent::Toggle,
            HotkeyAction::ToggleMode => HotkeyEvent::ToggleMode,
            HotkeyAction::CycleProfile => HotkeyEvent::CycleProfile,
            HotkeyAction::PasteLast => HotkeyEvent::PasteLast,
        };
        self.events.push(event);
    }

    /// Clears chord state after a configuration change, suspension, or
    /// recording. An active push-to-talk is cancelled. Physical key state and
    /// the swallow bookkeeping survive so key-ups stay consistent; modifiers
    /// still held cannot fire anything until they are all released.
    fn reset(&mut self) {
        self.pending_push_to_talk = None;
        self.end_push_to_talk(true);
        self.active_key_push_to_talk = None;
        self.release_candidates = ActionSet::EMPTY;
        self.mode_switch_taps.reset();
        self.active_modifier_actions = if self.suspended || self.recorder.is_some() {
            ActionSet::EMPTY
        } else {
            self.matching_modifier_actions()
        };
        self.chord_consumed = !self.physical.modifiers.is_empty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use whisprgo_core::hotkey::Modifier::*;

    use HotkeyEvent::*;

    const NUM0: u16 = vk::NUMPAD0;
    const LCTRL: u16 = vk::LCONTROL;
    const RCTRL: u16 = vk::RCONTROL;
    const LSHIFT: u16 = vk::LSHIFT;
    const RSHIFT: u16 = vk::RSHIFT;
    const LALT: u16 = vk::LMENU;
    const RALT: u16 = vk::RMENU;
    const KEY_A: u16 = 0x41;
    const KEY_C: u16 = 0x43;
    const KEY_V: u16 = 0x56;

    /// Drives an [`Engine`] with a virtual clock.
    struct Rig {
        engine: Engine,
        now: Instant,
    }

    impl Rig {
        fn new() -> Self {
            Self::with(HotkeyConfiguration::default())
        }

        fn with(config: HotkeyConfiguration) -> Self {
            Self {
                engine: Engine::new(config),
                now: Instant::now(),
            }
        }

        fn advance(&mut self, ms: u64) -> &mut Self {
            self.now += Duration::from_millis(ms);
            self.engine.tick(self.now);
            self
        }

        fn down(&mut self, code: u16) -> bool {
            self.engine.handle(code, true, self.now)
        }

        fn up(&mut self, code: u16) -> bool {
            self.engine.handle(code, false, self.now)
        }

        fn tap(&mut self, code: u16) -> (bool, bool) {
            let d = self.down(code);
            self.advance(30);
            let u = self.up(code);
            (d, u)
        }

        fn events(&mut self) -> Vec<HotkeyEvent> {
            self.engine.take_events()
        }
    }

    fn modifier_ptt_config(requirements: &[ModifierRequirement]) -> HotkeyConfiguration {
        HotkeyConfiguration {
            push_to_talk: HotkeyShortcut::modifier_chord(requirements),
            toggle_dictation: HotkeyShortcut::modifier_chord(&[
                ModifierRequirement::any(Control),
                ModifierRequirement::any(Shift),
            ]),
            ..HotkeyConfiguration::default()
        }
    }

    // ---- default key push-to-talk ---------------------------------------

    #[test]
    fn numpad_zero_hold_is_push_to_talk_and_is_swallowed() {
        let mut rig = Rig::new();
        assert!(rig.down(NUM0), "Numpad 0 down must be swallowed");
        assert_eq!(rig.events(), vec![PushToTalkBegan]);
        assert_eq!(rig.engine.held_swallowed_keys(), 1);

        // Auto-repeat while held: swallowed, nothing fires again.
        for _ in 0..5 {
            rig.advance(33);
            assert!(rig.down(NUM0));
        }
        assert!(rig.events().is_empty());

        rig.advance(500);
        assert!(rig.up(NUM0), "Numpad 0 up must be swallowed");
        assert_eq!(rig.events(), vec![PushToTalkEnded]);
        assert_eq!(rig.engine.held_swallowed_keys(), 0);
    }

    #[test]
    fn ctrl_numpad_zero_toggles_and_modifiers_pass_through() {
        let mut rig = Rig::new();
        assert!(!rig.down(LCTRL), "modifiers are never swallowed");
        assert!(rig.down(NUM0));
        assert_eq!(rig.events(), vec![Toggle]);
        rig.advance(300);
        assert!(rig.down(NUM0), "repeat swallowed");
        assert!(rig.events().is_empty(), "repeat does not toggle again");
        assert!(rig.up(NUM0));
        assert!(!rig.up(LCTRL));
        assert!(rig.events().is_empty());

        // Right Ctrl works as well (any side).
        rig.down(RCTRL);
        assert!(rig.down(NUM0));
        rig.up(NUM0);
        rig.up(RCTRL);
        assert_eq!(rig.events(), vec![Toggle]);
    }

    #[test]
    fn pressing_ctrl_while_holding_numpad_zero_promotes() {
        let mut rig = Rig::new();
        rig.down(NUM0);
        assert_eq!(rig.events(), vec![PushToTalkBegan]);
        rig.advance(800);
        assert!(!rig.down(LCTRL));
        assert_eq!(rig.events(), vec![PushToTalkPromoted]);

        // Ctrl auto-repeat and Numpad 0 auto-repeat with Ctrl held change nothing.
        rig.advance(300);
        assert!(!rig.down(LCTRL));
        assert!(rig.down(NUM0));
        // Releasing in either order neither ends nor toggles.
        assert!(rig.up(NUM0));
        assert!(!rig.up(LCTRL));
        assert!(rig.events().is_empty());

        // A later Ctrl + Numpad 0 stops the hands-free recording.
        rig.advance(2000);
        rig.down(LCTRL);
        assert!(rig.down(NUM0));
        assert_eq!(rig.events(), vec![Toggle]);
        rig.up(NUM0);
        rig.up(LCTRL);
    }

    #[test]
    fn promotion_then_releasing_ctrl_first_does_not_restart_push_to_talk() {
        let mut rig = Rig::new();
        rig.down(NUM0);
        rig.advance(200);
        rig.down(LCTRL);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkPromoted]);
        rig.advance(100);
        rig.up(LCTRL);
        rig.advance(100);
        assert!(rig.down(NUM0), "still a repeat of the held key");
        assert!(rig.up(NUM0));
        assert!(rig.events().is_empty());
        // The next press is a fresh push-to-talk.
        rig.down(NUM0);
        rig.up(NUM0);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkEnded]);
    }

    #[test]
    fn shift_with_numpad_zero_is_not_a_shortcut() {
        let mut rig = Rig::new();
        rig.down(LSHIFT);
        assert!(
            !rig.down(NUM0),
            "Shift + Numpad 0 is not configured: pass through"
        );
        assert!(!rig.up(NUM0));
        rig.up(LSHIFT);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn unrelated_keys_pass_through_and_do_not_disturb_key_push_to_talk() {
        let mut rig = Rig::new();
        assert!(!rig.down(KEY_A));
        assert!(!rig.up(KEY_A));
        rig.down(NUM0);
        assert!(!rig.down(KEY_A));
        assert!(!rig.up(KEY_A));
        rig.up(NUM0);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkEnded]);
    }

    #[test]
    fn paste_last_fires_on_ctrl_alt_v_and_requests_menu_mask() {
        let mut rig = Rig::new();
        rig.down(LCTRL);
        rig.down(LALT);
        assert!(rig.down(KEY_V));
        assert!(
            rig.engine.take_mask_request(),
            "Alt is held: mask the menu bar"
        );
        assert!(rig.up(KEY_V));
        rig.up(LALT);
        rig.up(LCTRL);
        assert_eq!(rig.events(), vec![PasteLast]);
        // Plain V and Ctrl + V pass through.
        assert!(!rig.down(KEY_V));
        rig.up(KEY_V);
        rig.down(LCTRL);
        assert!(!rig.down(KEY_V));
        rig.up(KEY_V);
        rig.up(LCTRL);
        assert!(rig.events().is_empty());
        assert!(!rig.engine.take_mask_request());
    }

    #[test]
    fn altgr_reports_right_alt_only() {
        // The fake left Ctrl of AltGr never reaches the engine (keys::normalize
        // drops it), so AltGr + V is Right Alt + V, not Ctrl + Alt + V.
        let mut rig = Rig::new();
        rig.down(RALT);
        assert!(!rig.down(KEY_V));
        rig.up(KEY_V);
        rig.up(RALT);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn paste_last_after_promotion() {
        let mut rig = Rig::new();
        rig.down(NUM0);
        rig.down(LCTRL);
        rig.down(LALT);
        // Ctrl alone promoted; then Ctrl + Alt + V pastes.
        assert!(rig.down(KEY_V));
        assert_eq!(
            rig.events(),
            vec![PushToTalkBegan, PushToTalkPromoted, PasteLast]
        );
    }

    // ---- modifier-chord push-to-talk --------------------------------------

    #[test]
    fn modifier_chord_push_to_talk_waits_for_disambiguation() {
        let mut rig = Rig::with(modifier_ptt_config(&[ModifierRequirement::new(
            Control,
            Side::Right,
        )]));
        assert!(!rig.down(RCTRL));
        assert_eq!(
            rig.engine.deadline(),
            Some(rig.now + MODIFIER_CHORD_DISAMBIGUATION)
        );
        rig.advance(39);
        assert!(rig.events().is_empty(), "not before 40 ms");
        rig.advance(1);
        assert_eq!(rig.events(), vec![PushToTalkBegan]);
        assert_eq!(rig.engine.deadline(), None);
        // Repeats of the held modifier change nothing.
        rig.advance(500);
        rig.down(RCTRL);
        rig.advance(33);
        rig.down(RCTRL);
        assert!(rig.events().is_empty());
        assert!(!rig.up(RCTRL));
        assert_eq!(rig.events(), vec![PushToTalkEnded]);
    }

    #[test]
    fn modifier_chord_extended_within_window_becomes_toggle() {
        let mut rig = Rig::with(modifier_ptt_config(&[ModifierRequirement::any(Control)]));
        rig.down(LCTRL);
        rig.advance(20);
        rig.down(LSHIFT);
        assert_eq!(
            rig.events(),
            vec![Toggle],
            "Ctrl + Shift within 40 ms is the toggle"
        );
        rig.advance(100);
        assert!(
            rig.events().is_empty(),
            "the pending push-to-talk was cancelled"
        );
        rig.up(LSHIFT);
        rig.up(LCTRL);
        rig.advance(100);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn modifier_chord_extended_after_start_is_promoted() {
        let mut rig = Rig::with(modifier_ptt_config(&[ModifierRequirement::any(Control)]));
        rig.down(LCTRL);
        rig.advance(300);
        rig.down(LSHIFT);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkPromoted]);
        rig.up(LSHIFT);
        rig.up(LCTRL);
        rig.advance(100);
        assert!(
            rig.events().is_empty(),
            "releasing after promotion neither ends nor restarts"
        );
        // Releasing Shift while Ctrl stays held must not restart push-to-talk.
        rig.down(LCTRL);
        rig.advance(100);
        rig.down(LSHIFT);
        rig.up(LSHIFT);
        rig.advance(100);
        rig.up(LCTRL);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkPromoted]);
    }

    #[test]
    fn typing_into_a_modifier_push_to_talk_chord_cancels_it() {
        let mut rig = Rig::with(modifier_ptt_config(&[ModifierRequirement::any(Control)]));
        rig.down(LCTRL);
        rig.advance(200);
        assert_eq!(rig.events(), vec![PushToTalkBegan]);
        assert!(!rig.down(KEY_C), "Ctrl + C still reaches the app");
        assert_eq!(rig.events(), vec![PushToTalkCancelled]);
        rig.up(KEY_C);
        rig.advance(200);
        assert!(rig.events().is_empty(), "no restart while Ctrl stays held");
        rig.up(LCTRL);
        assert!(rig.events().is_empty());

        // Typed within the disambiguation window: push-to-talk never starts.
        rig.down(LCTRL);
        rig.advance(10);
        rig.down(KEY_C);
        rig.up(KEY_C);
        rig.advance(200);
        rig.up(LCTRL);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn another_modifier_cancels_modifier_push_to_talk() {
        let mut rig = Rig::with(modifier_ptt_config(&[ModifierRequirement::new(
            Control,
            Side::Right,
        )]));
        rig.down(RCTRL);
        rig.advance(100);
        rig.down(LALT);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkCancelled]);
        rig.up(LALT);
        rig.advance(100);
        rig.up(RCTRL);
        assert!(rig.events().is_empty());
    }

    // ---- mode switch and profile chord ------------------------------------

    #[test]
    fn double_tap_right_shift_switches_mode() {
        let mut rig = Rig::new();
        let (d, u) = rig.tap(RSHIFT);
        assert!(!d && !u, "Shift is never swallowed");
        assert!(rig.events().is_empty(), "first tap only arms");
        rig.advance(150);
        rig.tap(RSHIFT);
        assert_eq!(rig.events(), vec![ToggleMode]);
        // A third tap re-arms instead of firing again.
        rig.advance(100);
        rig.tap(RSHIFT);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn slow_double_tap_does_not_switch_mode() {
        let mut rig = Rig::new();
        rig.tap(RSHIFT);
        rig.advance(600);
        rig.tap(RSHIFT);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn typing_shift_letter_is_not_a_tap() {
        let mut rig = Rig::new();
        // Shift + A, Shift + A quickly: two capitals, not a double-tap.
        rig.down(RSHIFT);
        assert!(!rig.down(KEY_A));
        rig.up(KEY_A);
        rig.up(RSHIFT);
        rig.advance(100);
        rig.down(RSHIFT);
        rig.down(KEY_A);
        rig.up(KEY_A);
        rig.up(RSHIFT);
        assert!(rig.events().is_empty());

        // A capital between two taps breaks the double-tap.
        rig.advance(100);
        rig.tap(RSHIFT);
        rig.advance(50);
        rig.down(RSHIFT);
        rig.down(KEY_A);
        rig.up(KEY_A);
        rig.up(RSHIFT);
        assert!(rig.events().is_empty());

        // Left Shift is not Right Shift, and both together are not a Right Shift tap.
        rig.advance(500);
        rig.tap(LSHIFT);
        rig.advance(50);
        rig.tap(LSHIFT);
        rig.advance(500);
        rig.down(LSHIFT);
        rig.down(RSHIFT);
        rig.up(RSHIFT);
        rig.up(LSHIFT);
        rig.advance(50);
        rig.down(LSHIFT);
        rig.down(RSHIFT);
        rig.up(RSHIFT);
        rig.up(LSHIFT);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn another_modifier_between_taps_breaks_double_tap() {
        let mut rig = Rig::new();
        rig.tap(RSHIFT);
        rig.advance(50);
        rig.tap(LCTRL);
        rig.advance(50);
        rig.tap(RSHIFT);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn right_ctrl_right_shift_cycles_profile_on_release() {
        let mut rig = Rig::new();
        rig.down(RCTRL);
        rig.down(RSHIFT);
        assert!(rig.events().is_empty(), "fires on release, not on press");
        rig.advance(80);
        rig.up(RSHIFT);
        assert_eq!(rig.events(), vec![CycleProfile]);
        rig.up(RCTRL);
        assert!(rig.events().is_empty());

        // Releasing Ctrl first fires too, and the leftover Right Shift does not
        // count as a mode-switch tap.
        rig.advance(100);
        rig.down(RCTRL);
        rig.down(RSHIFT);
        rig.up(RCTRL);
        assert_eq!(rig.events(), vec![CycleProfile]);
        rig.up(RSHIFT);
        rig.advance(100);
        rig.tap(RSHIFT);
        assert!(rig.events().is_empty(), "one real tap only arms the gate");
    }

    #[test]
    fn profile_chord_with_typing_does_not_fire() {
        let mut rig = Rig::new();
        rig.down(RCTRL);
        rig.down(RSHIFT);
        assert!(!rig.down(KEY_A));
        rig.up(KEY_A);
        rig.up(RSHIFT);
        rig.up(RCTRL);
        // Left Ctrl + Right Shift is not the profile chord.
        rig.down(LCTRL);
        rig.down(RSHIFT);
        rig.up(RSHIFT);
        rig.up(LCTRL);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn mode_switch_while_key_push_to_talk_cancels_it() {
        let mut rig = Rig::new();
        rig.down(NUM0);
        rig.tap(RSHIFT);
        rig.advance(50);
        rig.tap(RSHIFT);
        assert_eq!(
            rig.events(),
            vec![PushToTalkBegan, PushToTalkCancelled, ToggleMode]
        );
        assert!(rig.up(NUM0), "still swallowed");
        assert!(rig.events().is_empty());
    }

    // ---- configuration changes, suspension --------------------------------

    #[test]
    fn update_cancels_active_push_to_talk_and_keeps_key_up_swallowed() {
        let mut rig = Rig::new();
        rig.down(NUM0);
        rig.engine.update(HotkeyConfiguration::default());
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkCancelled]);
        assert!(
            rig.down(NUM0),
            "repeat of a swallowed press stays swallowed"
        );
        assert!(rig.up(NUM0), "its key-up too");
        assert!(rig.events().is_empty());
    }

    #[test]
    fn update_resets_pending_chords() {
        let mut rig = Rig::new();
        rig.tap(RSHIFT);
        rig.engine.update(HotkeyConfiguration::default());
        rig.advance(50);
        rig.tap(RSHIFT);
        assert!(rig.events().is_empty(), "the armed tap was forgotten");

        // A modifier held across the update cannot fire until released.
        let mut rig = Rig::with(modifier_ptt_config(&[ModifierRequirement::any(Control)]));
        rig.down(LCTRL);
        rig.engine
            .update(modifier_ptt_config(&[ModifierRequirement::any(Control)]));
        rig.advance(100);
        rig.up(LCTRL);
        assert!(rig.events().is_empty());
        rig.down(LCTRL);
        rig.advance(50);
        rig.up(LCTRL);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkEnded]);
    }

    #[test]
    fn update_applies_new_shortcuts() {
        let mut rig = Rig::new();
        let config = HotkeyConfiguration {
            push_to_talk: HotkeyShortcut::key(vk::F1 + 12, &[]),
            ..HotkeyConfiguration::default()
        };
        rig.engine.update(config);
        assert!(!rig.down(NUM0), "Numpad 0 is no longer a shortcut");
        rig.up(NUM0);
        assert!(rig.down(vk::F1 + 12));
        rig.up(vk::F1 + 12);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkEnded]);
    }

    #[test]
    fn suspended_engine_fires_nothing_and_swallows_nothing_new() {
        let mut rig = Rig::new();
        rig.down(NUM0);
        rig.engine.set_suspended(true);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkCancelled]);
        assert!(
            rig.up(NUM0),
            "the key-up of an already swallowed press stays swallowed"
        );
        assert!(!rig.down(NUM0));
        assert!(!rig.up(NUM0));
        rig.down(LCTRL);
        assert!(!rig.down(NUM0));
        rig.up(NUM0);
        rig.up(LCTRL);
        rig.tap(RSHIFT);
        rig.tap(RSHIFT);
        assert!(rig.events().is_empty());
        rig.engine.set_suspended(false);
        assert!(rig.down(NUM0));
        rig.up(NUM0);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkEnded]);
    }

    #[test]
    fn stale_modifier_is_released_without_firing() {
        let mut rig = Rig::new();
        rig.down(LCTRL);
        // The Ctrl key-up was lost (lock screen); the system reports it up.
        rig.engine.release_stale_modifiers(|_| false);
        assert!(rig.down(NUM0), "plain Numpad 0 again");
        rig.up(NUM0);
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkEnded]);
    }

    #[test]
    fn mouse_side_button_shortcut() {
        let mut config = HotkeyConfiguration::default();
        assert!(!Engine::new(config.clone()).wants_mouse());
        config.push_to_talk = HotkeyShortcut::key(vk::XBUTTON1, &[]);
        let mut rig = Rig::with(config);
        assert!(rig.engine.wants_mouse());
        assert!(rig.down(vk::XBUTTON1));
        assert!(rig.up(vk::XBUTTON1));
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkEnded]);
    }

    // ---- recording --------------------------------------------------------

    fn record(rig: &mut Rig) -> Option<RecordedShortcut> {
        rig.engine.take_recorded()
    }

    #[test]
    fn records_key_with_held_modifiers_any_side() {
        let mut rig = Rig::new();
        rig.engine.begin_recording();
        assert!(rig.engine.wants_mouse());
        assert!(rig.down(RCTRL), "modifiers are swallowed while recording");
        assert!(rig.down(LALT));
        assert!(rig.down(KEY_V));
        assert_eq!(
            record(&mut rig),
            Some(RecordedShortcut::Shortcut(HotkeyShortcut::key(
                KEY_V,
                &[Control, Alt]
            )))
        );
        assert!(!rig.engine.is_recording());
        assert!(rig.up(KEY_V), "key-up of the recorded key is swallowed");
        assert!(
            rig.up(LALT),
            "modifier ups whose downs were swallowed are swallowed"
        );
        assert!(rig.up(RCTRL));
        assert!(
            rig.events().is_empty(),
            "nothing fires while or right after recording"
        );
        // Back to normal: Ctrl+Alt+V now pastes (default), Ctrl is not swallowed.
        assert!(!rig.down(LCTRL));
        assert!(!rig.up(LCTRL));
    }

    #[test]
    fn records_numpad_zero_alone() {
        let mut rig = Rig::new();
        rig.engine.begin_recording();
        assert!(rig.down(NUM0));
        assert_eq!(
            record(&mut rig),
            Some(RecordedShortcut::Shortcut(HotkeyShortcut::key(NUM0, &[])))
        );
        assert!(rig.up(NUM0));
        assert!(
            rig.events().is_empty(),
            "recording Numpad 0 does not start push-to-talk"
        );
    }

    #[test]
    fn records_sided_modifier_chord_on_release() {
        let mut rig = Rig::new();
        rig.engine.begin_recording();
        rig.down(RCTRL);
        rig.down(RSHIFT);
        assert_eq!(record(&mut rig), None);
        rig.up(RSHIFT);
        assert_eq!(
            record(&mut rig),
            None,
            "completes once every modifier is released"
        );
        rig.up(RCTRL);
        assert_eq!(
            record(&mut rig),
            Some(RecordedShortcut::Shortcut(HotkeyShortcut::modifier_chord(
                &[
                    ModifierRequirement::new(Control, Side::Right),
                    ModifierRequirement::new(Shift, Side::Right),
                ]
            )))
        );
        assert!(rig.events().is_empty());
        // The chord just recorded does not count as a first mode-switch tap.
        rig.tap(RSHIFT);
        assert!(rig.events().is_empty());
    }

    #[test]
    fn records_single_right_shift() {
        let mut rig = Rig::new();
        rig.engine.begin_recording();
        assert!(rig.down(RSHIFT));
        assert!(rig.up(RSHIFT));
        assert_eq!(
            record(&mut rig),
            Some(RecordedShortcut::Shortcut(HotkeyShortcut::modifier_chord(
                &[ModifierRequirement::new(Shift, Side::Right)]
            )))
        );
    }

    #[test]
    fn recording_esc_cancels_and_shift_esc_records() {
        let mut rig = Rig::new();
        rig.engine.begin_recording();
        assert!(rig.down(vk::ESCAPE));
        assert_eq!(record(&mut rig), Some(RecordedShortcut::Cancelled));
        assert!(rig.up(vk::ESCAPE));

        rig.engine.begin_recording();
        rig.down(LSHIFT);
        rig.down(vk::ESCAPE);
        assert_eq!(
            record(&mut rig),
            Some(RecordedShortcut::Shortcut(HotkeyShortcut::key(
                vk::ESCAPE,
                &[Shift]
            )))
        );
        rig.up(vk::ESCAPE);
        rig.up(LSHIFT);
    }

    #[test]
    fn cancel_recording_reports_cancelled_once() {
        let mut rig = Rig::new();
        assert!(!rig.engine.cancel_recording());
        rig.engine.begin_recording();
        assert!(rig.engine.cancel_recording());
        assert_eq!(record(&mut rig), Some(RecordedShortcut::Cancelled));
        assert!(!rig.engine.cancel_recording());
        assert!(!rig.down(KEY_A), "typing works normally again");
    }

    #[test]
    fn recording_cancels_active_push_to_talk() {
        let mut rig = Rig::new();
        rig.down(NUM0);
        rig.engine.begin_recording();
        assert_eq!(rig.events(), vec![PushToTalkBegan, PushToTalkCancelled]);
        assert!(rig.up(NUM0));
        assert_eq!(
            record(&mut rig),
            None,
            "the key-up of an earlier press does not record"
        );
    }

    #[test]
    fn modifier_held_before_recording_is_included() {
        let mut rig = Rig::new();
        assert!(!rig.down(LCTRL), "pressed before recording: passes through");
        rig.engine.begin_recording();
        assert!(rig.down(vk::F1 + 4));
        assert_eq!(
            record(&mut rig),
            Some(RecordedShortcut::Shortcut(HotkeyShortcut::key(
                vk::F1 + 4,
                &[Control]
            )))
        );
        assert!(rig.up(vk::F1 + 4));
        assert!(
            !rig.up(LCTRL),
            "its key-up passes through as its key-down did"
        );
    }
}
