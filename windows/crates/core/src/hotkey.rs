//! Global shortcut model, shared by the keyboard hook (`whisprgo-input`) and
//! the settings UI. Pure data: nothing here touches Win32.
//!
//! Keys are identified by a *normalized* Windows virtual-key code. The hook
//! normalizes numpad keys so that Numpad 0 is `VK_NUMPAD0` whether or not Num
//! Lock is on (with Num Lock off Windows reports it as a non-extended
//! `VK_INSERT`), and maps generic modifier VKs to their left/right variants.

use serde::{Deserialize, Serialize};
use std::time::Duration;

pub mod vk {
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const RETURN: u16 = 0x0D;
    pub const PAUSE: u16 = 0x13;
    pub const CAPITAL: u16 = 0x14;
    pub const ESCAPE: u16 = 0x1B;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21;
    pub const NEXT: u16 = 0x22;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const SNAPSHOT: u16 = 0x2C;
    pub const INSERT: u16 = 0x2D;
    pub const DELETE: u16 = 0x2E;
    pub const LWIN: u16 = 0x5B;
    pub const RWIN: u16 = 0x5C;
    pub const APPS: u16 = 0x5D;
    pub const NUMPAD0: u16 = 0x60;
    pub const NUMPAD9: u16 = 0x69;
    pub const MULTIPLY: u16 = 0x6A;
    pub const ADD: u16 = 0x6B;
    pub const SEPARATOR: u16 = 0x6C;
    pub const SUBTRACT: u16 = 0x6D;
    pub const DECIMAL: u16 = 0x6E;
    pub const DIVIDE: u16 = 0x6F;
    pub const F1: u16 = 0x70;
    pub const F24: u16 = 0x87;
    pub const NUMLOCK: u16 = 0x90;
    pub const SCROLL: u16 = 0x91;
    pub const LSHIFT: u16 = 0xA0;
    pub const RSHIFT: u16 = 0xA1;
    pub const LCONTROL: u16 = 0xA2;
    pub const RCONTROL: u16 = 0xA3;
    pub const LMENU: u16 = 0xA4;
    pub const RMENU: u16 = 0xA5;
    /// Synthetic code used by the hook for the numpad Enter key (extended VK_RETURN).
    pub const NUMPAD_ENTER: u16 = 0x0E;
    pub const XBUTTON1: u16 = 0x05;
    pub const XBUTTON2: u16 = 0x06;
    pub const MBUTTON: u16 = 0x04;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum HotkeyAction {
    PushToTalk,
    ToggleDictation,
    ToggleMode,
    CycleProfile,
    PasteLast,
}

impl HotkeyAction {
    pub const ALL: [Self; 5] = [
        Self::PushToTalk,
        Self::ToggleDictation,
        Self::ToggleMode,
        Self::CycleProfile,
        Self::PasteLast,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::PushToTalk => "Push to talk",
            Self::ToggleDictation => "Start or stop dictation",
            Self::ToggleMode => "Switch mode",
            Self::CycleProfile => "Next Pro profile",
            Self::PasteLast => "Paste last dictation",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Self::PushToTalk => "Hold this shortcut while speaking",
            Self::ToggleDictation => "Press once to start, then again to stop",
            Self::ToggleMode => {
                "Cycles Fast, Pro, and ChatGPT while WhisprGo is idle. Modifier-only shortcuts need a double-tap so ordinary Shift presses never switch modes."
            }
            Self::CycleProfile => "Available in Pro Mode while idle",
            Self::PasteLast => "Inserts the most recent completed dictation",
        }
    }

    /// Modifier-only shortcuts for these actions fire when the chord is released,
    /// so they never interfere with a chord the user is still building.
    pub fn fires_modifier_shortcut_on_release(self) -> bool {
        matches!(self, Self::ToggleMode | Self::CycleProfile)
    }

    /// A lone modifier such as Right Shift is pressed constantly while typing.
    /// Switching modes from one requires two quick taps.
    pub fn requires_double_tap(self, shortcut: &HotkeyShortcut) -> bool {
        self == Self::ToggleMode && matches!(shortcut, HotkeyShortcut::ModifierChord { .. })
    }
}

/// Recognizes two releases of the same shortcut in quick succession.
#[derive(Clone, Copy, Debug, Default)]
pub struct DoubleTapGate {
    armed_at: Option<std::time::Instant>,
}

impl DoubleTapGate {
    pub const WINDOW: Duration = Duration::from_millis(450);

    /// Returns true on the second tap within the window. A first tap, or a tap
    /// after the window lapsed, only arms the gate.
    pub fn register_tap(&mut self, now: std::time::Instant) -> bool {
        if let Some(armed) = self.armed_at
            && now >= armed
            && now - armed <= Self::WINDOW
        {
            self.armed_at = None;
            return true;
        }
        self.armed_at = Some(now);
        false
    }

    pub fn reset(&mut self) {
        self.armed_at = None;
    }
}

/// Push-to-talk on a modifier-only chord waits this long before starting, so a
/// chord that extends it into the toggle shortcut is not mistaken for push-to-talk.
pub const MODIFIER_CHORD_DISAMBIGUATION: Duration = Duration::from_millis(40);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Modifier {
    Control,
    Alt,
    Shift,
    Win,
}

impl Modifier {
    pub const ALL: [Self; 4] = [Self::Control, Self::Alt, Self::Shift, Self::Win];

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Control => "Ctrl",
            Self::Alt => "Alt",
            Self::Shift => "Shift",
            Self::Win => "Win",
        }
    }

    /// Left and right virtual-key codes of this modifier.
    pub fn vks(self) -> (u16, u16) {
        match self {
            Self::Control => (vk::LCONTROL, vk::RCONTROL),
            Self::Alt => (vk::LMENU, vk::RMENU),
            Self::Shift => (vk::LSHIFT, vk::RSHIFT),
            Self::Win => (vk::LWIN, vk::RWIN),
        }
    }

    /// The modifier and side a (normalized, sided) virtual key represents.
    pub fn from_vk(code: u16) -> Option<(Self, Side)> {
        Some(match code {
            vk::LCONTROL => (Self::Control, Side::Left),
            vk::RCONTROL => (Self::Control, Side::Right),
            vk::LMENU => (Self::Alt, Side::Left),
            vk::RMENU => (Self::Alt, Side::Right),
            vk::LSHIFT => (Self::Shift, Side::Left),
            vk::RSHIFT => (Self::Shift, Side::Right),
            vk::LWIN => (Self::Win, Side::Left),
            vk::RWIN => (Self::Win, Side::Right),
            _ => return None,
        })
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord,
)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    #[default]
    Any,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub struct ModifierRequirement {
    pub modifier: Modifier,
    #[serde(default)]
    pub side: Side,
}

impl ModifierRequirement {
    pub const fn new(modifier: Modifier, side: Side) -> Self {
        Self { modifier, side }
    }

    pub const fn any(modifier: Modifier) -> Self {
        Self {
            modifier,
            side: Side::Any,
        }
    }

    pub fn display_text(&self) -> String {
        match self.side {
            Side::Any => self.modifier.symbol().to_string(),
            Side::Left => format!("Left {}", self.modifier.symbol()),
            Side::Right => format!("Right {}", self.modifier.symbol()),
        }
    }

    /// Whether a pressed, sided modifier key satisfies this requirement.
    pub fn accepts(&self, modifier: Modifier, side: Side) -> bool {
        self.modifier == modifier && (self.side == Side::Any || self.side == side)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum HotkeyShortcut {
    /// A non-modifier key (keyboard key or mouse side button) plus the exact set
    /// of held modifiers, either side.
    Key { vk: u16, modifiers: Vec<Modifier> },
    /// Modifier keys only, such as Right Ctrl + Right Shift.
    ModifierChord {
        requirements: Vec<ModifierRequirement>,
    },
}

impl HotkeyShortcut {
    pub fn key(vk: u16, modifiers: &[Modifier]) -> Self {
        let mut modifiers = modifiers.to_vec();
        modifiers.sort();
        modifiers.dedup();
        Self::Key { vk, modifiers }
    }

    pub fn modifier_chord(requirements: &[ModifierRequirement]) -> Self {
        let mut requirements = requirements.to_vec();
        requirements.sort();
        requirements.dedup();
        Self::ModifierChord { requirements }
    }

    pub fn display_components(&self) -> Vec<String> {
        match self {
            Self::Key { vk, modifiers } => modifiers
                .iter()
                .map(|m| m.symbol().to_string())
                .chain(std::iter::once(key_name(*vk)))
                .collect(),
            Self::ModifierChord { requirements } => requirements
                .iter()
                .map(ModifierRequirement::display_text)
                .collect(),
        }
    }

    pub fn display_text(&self) -> String {
        self.display_components().join(" + ")
    }

    /// Why this shortcut cannot be saved, if it cannot.
    pub fn validation_message(&self) -> Option<&'static str> {
        match self {
            Self::Key { vk, modifiers } => {
                if Modifier::from_vk(*vk).is_some() {
                    return Some("Record modifier-only shortcuts by releasing the keys together.");
                }
                if modifiers.is_empty() && !is_standalone_key(*vk) {
                    return Some(
                        "Add Ctrl, Alt, Shift, or Win so ordinary typing stays available. Function keys, numpad keys, and mouse side buttons work alone.",
                    );
                }
                None
            }
            Self::ModifierChord { requirements } => {
                if requirements.is_empty() {
                    return Some("Press at least one modifier key.");
                }
                let mut kinds: Vec<_> = requirements.iter().map(|r| r.modifier).collect();
                kinds.sort();
                kinds.dedup();
                if kinds.len() != requirements.len() {
                    return Some("Use only one side of each modifier in a shortcut.");
                }
                None
            }
        }
    }

    pub fn conflicts_with(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Key {
                    vk: a,
                    modifiers: am,
                },
                Self::Key {
                    vk: b,
                    modifiers: bm,
                },
            ) => a == b && am == bm,
            (
                Self::ModifierChord { requirements: lhs },
                Self::ModifierChord { requirements: rhs },
            ) => {
                let mut lk: Vec<_> = lhs.iter().map(|r| r.modifier).collect();
                let mut rk: Vec<_> = rhs.iter().map(|r| r.modifier).collect();
                lk.sort();
                rk.sort();
                if lk != rk {
                    return false;
                }
                lhs.iter().all(|l| {
                    rhs.iter()
                        .find(|r| r.modifier == l.modifier)
                        .is_some_and(|r| {
                            l.side == Side::Any || r.side == Side::Any || l.side == r.side
                        })
                })
            }
            _ => false,
        }
    }

    pub fn is_modifier_chord(&self) -> bool {
        matches!(self, Self::ModifierChord { .. })
    }
}

/// Keys that may be used without a modifier because ordinary typing never
/// produces them: function keys, the numpad, Pause, Scroll Lock, Insert, and
/// mouse side buttons.
pub fn is_standalone_key(code: u16) -> bool {
    matches!(code,
        vk::F1..=vk::F24
        | vk::NUMPAD0..=vk::NUMPAD9
        | vk::MULTIPLY | vk::ADD | vk::SEPARATOR | vk::SUBTRACT | vk::DECIMAL | vk::DIVIDE
        | vk::NUMPAD_ENTER
        | vk::PAUSE | vk::SCROLL | vk::INSERT | vk::APPS
        | vk::XBUTTON1 | vk::XBUTTON2 | vk::MBUTTON)
}

/// A readable, layout-independent name for a normalized virtual key.
pub fn key_name(code: u16) -> String {
    let fixed = match code {
        vk::BACK => "Backspace",
        vk::TAB => "Tab",
        vk::RETURN => "Enter",
        vk::NUMPAD_ENTER => "Num Enter",
        vk::PAUSE => "Pause",
        vk::CAPITAL => "Caps Lock",
        vk::ESCAPE => "Esc",
        vk::SPACE => "Space",
        vk::PRIOR => "Page Up",
        vk::NEXT => "Page Down",
        vk::END => "End",
        vk::HOME => "Home",
        vk::LEFT => "←",
        vk::UP => "↑",
        vk::RIGHT => "→",
        vk::DOWN => "↓",
        vk::SNAPSHOT => "Print",
        vk::INSERT => "Insert",
        vk::DELETE => "Delete",
        vk::APPS => "Menu",
        vk::MULTIPLY => "Num *",
        vk::ADD => "Num +",
        vk::SEPARATOR => "Num ,",
        vk::SUBTRACT => "Num −",
        vk::DECIMAL => "Num .",
        vk::DIVIDE => "Num /",
        vk::NUMLOCK => "Num Lock",
        vk::SCROLL => "Scroll Lock",
        vk::MBUTTON => "Middle Mouse",
        vk::XBUTTON1 => "Mouse Back",
        vk::XBUTTON2 => "Mouse Forward",
        0xBA => ";",
        0xBB => "=",
        0xBC => ",",
        0xBD => "-",
        0xBE => ".",
        0xBF => "/",
        0xC0 => "`",
        0xDB => "[",
        0xDC => "\\",
        0xDD => "]",
        0xDE => "'",
        0xE2 => "<",
        _ => "",
    };
    if !fixed.is_empty() {
        return fixed.to_string();
    }
    match code {
        0x30..=0x39 | 0x41..=0x5A => char::from(code as u8).to_string(),
        vk::NUMPAD0..=vk::NUMPAD9 => format!("Num {}", code - vk::NUMPAD0),
        vk::F1..=vk::F24 => format!("F{}", code - vk::F1 + 1),
        _ => format!("Key {code:#04X}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyConfiguration {
    pub push_to_talk: HotkeyShortcut,
    pub toggle_dictation: HotkeyShortcut,
    pub toggle_mode: HotkeyShortcut,
    pub cycle_profile: HotkeyShortcut,
    pub paste_last: HotkeyShortcut,
}

impl Default for HotkeyConfiguration {
    fn default() -> Self {
        use Modifier::*;
        Self {
            // Hold Numpad 0 to talk; Ctrl + Numpad 0 starts hands-free dictation,
            // and pressing Ctrl while holding Numpad 0 locks it hands-free.
            push_to_talk: HotkeyShortcut::key(vk::NUMPAD0, &[]),
            toggle_dictation: HotkeyShortcut::key(vk::NUMPAD0, &[Control]),
            toggle_mode: HotkeyShortcut::modifier_chord(&[ModifierRequirement::new(
                Shift,
                Side::Right,
            )]),
            cycle_profile: HotkeyShortcut::modifier_chord(&[
                ModifierRequirement::new(Control, Side::Right),
                ModifierRequirement::new(Shift, Side::Right),
            ]),
            paste_last: HotkeyShortcut::key(0x56, &[Control, Alt]),
        }
    }
}

impl HotkeyConfiguration {
    pub fn get(&self, action: HotkeyAction) -> &HotkeyShortcut {
        match action {
            HotkeyAction::PushToTalk => &self.push_to_talk,
            HotkeyAction::ToggleDictation => &self.toggle_dictation,
            HotkeyAction::ToggleMode => &self.toggle_mode,
            HotkeyAction::CycleProfile => &self.cycle_profile,
            HotkeyAction::PasteLast => &self.paste_last,
        }
    }

    pub fn set(&mut self, action: HotkeyAction, shortcut: HotkeyShortcut) {
        match action {
            HotkeyAction::PushToTalk => self.push_to_talk = shortcut,
            HotkeyAction::ToggleDictation => self.toggle_dictation = shortcut,
            HotkeyAction::ToggleMode => self.toggle_mode = shortcut,
            HotkeyAction::CycleProfile => self.cycle_profile = shortcut,
            HotkeyAction::PasteLast => self.paste_last = shortcut,
        }
    }

    pub fn action_conflicting_with(
        &self,
        shortcut: &HotkeyShortcut,
        excluding: HotkeyAction,
    ) -> Option<HotkeyAction> {
        HotkeyAction::ALL
            .into_iter()
            .find(|action| *action != excluding && self.get(*action).conflicts_with(shortcut))
    }

    pub fn iter(&self) -> impl Iterator<Item = (HotkeyAction, &HotkeyShortcut)> {
        HotkeyAction::ALL
            .into_iter()
            .map(|action| (action, self.get(action)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_distinct() {
        let config = HotkeyConfiguration::default();
        for (action, shortcut) in config.iter() {
            assert_eq!(shortcut.validation_message(), None, "{action:?}");
            assert_eq!(
                config.action_conflicting_with(shortcut, action),
                None,
                "{action:?}"
            );
        }
        assert_eq!(config.push_to_talk.display_text(), "Num 0");
        assert_eq!(config.toggle_dictation.display_text(), "Ctrl + Num 0");
    }

    #[test]
    fn plain_letters_need_a_modifier() {
        assert!(
            HotkeyShortcut::key(0x41, &[])
                .validation_message()
                .is_some()
        );
        assert!(
            HotkeyShortcut::key(0x41, &[Modifier::Control])
                .validation_message()
                .is_none()
        );
    }

    #[test]
    fn any_side_conflicts_with_specific_side() {
        let any = HotkeyShortcut::modifier_chord(&[ModifierRequirement::any(Modifier::Shift)]);
        let right = HotkeyShortcut::modifier_chord(&[ModifierRequirement::new(
            Modifier::Shift,
            Side::Right,
        )]);
        let left = HotkeyShortcut::modifier_chord(&[ModifierRequirement::new(
            Modifier::Shift,
            Side::Left,
        )]);
        assert!(any.conflicts_with(&right));
        assert!(!left.conflicts_with(&right));
    }

    #[test]
    fn double_tap_window() {
        let mut gate = DoubleTapGate::default();
        let t0 = std::time::Instant::now();
        assert!(!gate.register_tap(t0));
        assert!(gate.register_tap(t0 + Duration::from_millis(300)));
        assert!(!gate.register_tap(t0 + Duration::from_millis(400)));
        assert!(!gate.register_tap(t0 + Duration::from_millis(1000)));
    }

    #[test]
    fn round_trips_json() {
        let config = HotkeyConfiguration::default();
        let json = serde_json::to_string(&config).unwrap();
        assert_eq!(
            serde_json::from_str::<HotkeyConfiguration>(&json).unwrap(),
            config
        );
    }
}
