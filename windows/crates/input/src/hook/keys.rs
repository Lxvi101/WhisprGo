//! Maps raw low-level hook key data to the normalized virtual-key codes of
//! `whisprgo_core::hotkey`. Pure; unit-tested without Win32.

use whisprgo_core::hotkey::vk;

/// "Menu mask" key (unassigned VK) sent while Alt or Win is held after a
/// swallowed shortcut, so releasing Alt does not open the menu bar and
/// releasing Win does not open Start. Always ignored by the hook.
pub(crate) const MASK_KEY: u16 = 0xE8;

const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_CLEAR: u16 = 0x0C;
const VK_NONE: u16 = 0xFF;

/// Scan-code bit Windows sets on modifier events it synthesizes itself: the
/// left Ctrl that accompanies AltGr (scan code 0x21D) and the temporary Shift
/// releases around numpad keys while Num Lock is on.
const FAKE_SCAN_BIT: u32 = 0x200;

pub(crate) fn is_modifier_vk(code: u16) -> bool {
    matches!(
        code,
        VK_SHIFT | VK_CONTROL | VK_MENU | 0xA0..=0xA5 | vk::LWIN | vk::RWIN
    )
}

/// Returns the normalized key, or `None` for events the hook must ignore
/// (synthesized modifiers, the mask key, keys without a virtual-key code).
pub(crate) fn normalize(vk_code: u32, scan_code: u32, extended: bool) -> Option<u16> {
    let code = u16::try_from(vk_code).ok()?;
    if code == 0 || code == VK_NONE || code == MASK_KEY {
        return None;
    }
    if is_modifier_vk(code) && scan_code & FAKE_SCAN_BIT != 0 {
        return None;
    }
    let scan = scan_code & 0xFF;
    Some(match code {
        VK_SHIFT => {
            if scan == 0x36 {
                vk::RSHIFT
            } else {
                vk::LSHIFT
            }
        }
        VK_CONTROL => {
            if extended {
                vk::RCONTROL
            } else {
                vk::LCONTROL
            }
        }
        VK_MENU => {
            if extended {
                vk::RMENU
            } else {
                vk::LMENU
            }
        }
        vk::RETURN if extended => vk::NUMPAD_ENTER,
        _ if !extended => numpad_key(scan, code).unwrap_or(code),
        _ => code,
    })
}

/// Numpad keys report navigation VKs while Num Lock is off (and while Shift
/// is held with Num Lock on). The dedicated navigation keys carry the
/// extended flag, so a non-extended numpad scan code identifies the numpad.
fn numpad_key(scan: u32, code: u16) -> Option<u16> {
    let (numpad, navigation): (u16, &[u16]) = match scan {
        0x52 => (vk::NUMPAD0, &[vk::INSERT]),
        0x4F => (vk::NUMPAD0 + 1, &[vk::END]),
        0x50 => (vk::NUMPAD0 + 2, &[vk::DOWN]),
        0x51 => (vk::NUMPAD0 + 3, &[vk::NEXT]),
        0x4B => (vk::NUMPAD0 + 4, &[vk::LEFT]),
        0x4C => (vk::NUMPAD0 + 5, &[VK_CLEAR]),
        0x4D => (vk::NUMPAD0 + 6, &[vk::RIGHT]),
        0x47 => (vk::NUMPAD0 + 7, &[vk::HOME]),
        0x48 => (vk::NUMPAD0 + 8, &[vk::UP]),
        0x49 => (vk::NUMPAD0 + 9, &[vk::PRIOR]),
        0x53 => (vk::DECIMAL, &[vk::DELETE, vk::SEPARATOR]),
        _ => return None,
    };
    (code == numpad || navigation.contains(&code)).then_some(numpad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numpad_zero_is_numpad_zero_regardless_of_num_lock() {
        // Num Lock on.
        assert_eq!(normalize(0x60, 0x52, false), Some(vk::NUMPAD0));
        // Num Lock off: VK_INSERT with the numpad scan code.
        assert_eq!(normalize(0x2D, 0x52, false), Some(vk::NUMPAD0));
        // The dedicated Insert key is extended.
        assert_eq!(normalize(0x2D, 0x52, true), Some(vk::INSERT));
    }

    #[test]
    fn other_numpad_keys_normalize() {
        assert_eq!(
            normalize(vk::END as u32, 0x4F, false),
            Some(vk::NUMPAD0 + 1)
        );
        assert_eq!(
            normalize(VK_CLEAR as u32, 0x4C, false),
            Some(vk::NUMPAD0 + 5)
        );
        assert_eq!(normalize(vk::PRIOR as u32, 0x49, false), Some(vk::NUMPAD9));
        assert_eq!(normalize(vk::DELETE as u32, 0x53, false), Some(vk::DECIMAL));
        assert_eq!(
            normalize(vk::DECIMAL as u32, 0x53, false),
            Some(vk::DECIMAL)
        );
        // Arrow keys stay arrows.
        assert_eq!(normalize(vk::LEFT as u32, 0x4B, true), Some(vk::LEFT));
        // A remapped layout that puts an unrelated VK on that scan code is left alone.
        assert_eq!(normalize(0x41, 0x52, false), Some(0x41));
    }

    #[test]
    fn numpad_enter_is_distinct() {
        assert_eq!(
            normalize(vk::RETURN as u32, 0x1C, true),
            Some(vk::NUMPAD_ENTER)
        );
        assert_eq!(normalize(vk::RETURN as u32, 0x1C, false), Some(vk::RETURN));
    }

    #[test]
    fn generic_modifiers_become_sided() {
        assert_eq!(normalize(VK_SHIFT as u32, 0x2A, false), Some(vk::LSHIFT));
        assert_eq!(normalize(VK_SHIFT as u32, 0x36, false), Some(vk::RSHIFT));
        assert_eq!(
            normalize(VK_CONTROL as u32, 0x1D, false),
            Some(vk::LCONTROL)
        );
        assert_eq!(normalize(VK_CONTROL as u32, 0x1D, true), Some(vk::RCONTROL));
        assert_eq!(normalize(VK_MENU as u32, 0x38, false), Some(vk::LMENU));
        assert_eq!(normalize(VK_MENU as u32, 0x38, true), Some(vk::RMENU));
        // Already sided codes (what the LL hook normally reports) pass through.
        assert_eq!(normalize(vk::RSHIFT as u32, 0x36, false), Some(vk::RSHIFT));
        assert_eq!(
            normalize(vk::RCONTROL as u32, 0x1D, true),
            Some(vk::RCONTROL)
        );
    }

    #[test]
    fn synthesized_modifiers_are_ignored() {
        // AltGr: fake left Ctrl (scan 0x21D), then a real right Alt.
        assert_eq!(normalize(vk::LCONTROL as u32, 0x21D, false), None);
        assert_eq!(normalize(vk::RMENU as u32, 0x38, true), Some(vk::RMENU));
        // Fake Shift release around numpad keys.
        assert_eq!(normalize(vk::LSHIFT as u32, 0x22A, true), None);
        // The mask key and VK 0xFF are never shortcuts.
        assert_eq!(normalize(MASK_KEY as u32, 0, false), None);
        assert_eq!(normalize(0xFF, 0x70, false), None);
    }
}
