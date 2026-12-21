//! Desktop integration tests for the global hook. They install real hooks
//! and inject keyboard input, so they are ignored by default. Run them on an
//! interactive desktop, one at a time:
//!
//! ```text
//! cargo test -p whisprgo-input --test desktop -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! The window, UI Automation, typing and clipboard tests live in
//! `src/desktop_tests.rs` (they need crate-internal clipboard snapshots).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use whisprgo_core::hotkey::{Modifier, ModifierRequirement, Side, vk};
use whisprgo_core::{HotkeyConfiguration, HotkeyShortcut};
use whisprgo_input::{HookOptions, HotkeyEvent, HotkeyMonitor};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
};

// ---- injected input -------------------------------------------------------

fn key(code: u16, scan: u16, up: bool, extended: bool) -> INPUT {
    let mut flags = if up {
        KEYEVENTF_KEYUP
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(code),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send(inputs: &[INPUT]) {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "SendInput was blocked");
}

fn press(code: u16, scan: u16, extended: bool) {
    send(&[key(code, scan, false, extended)]);
}

fn release(code: u16, scan: u16, extended: bool) {
    send(&[key(code, scan, true, extended)]);
}

fn is_down(code: u16) -> bool {
    (unsafe { GetAsyncKeyState(i32::from(code)) }) < 0
}

struct Events(mpsc::Receiver<HotkeyEvent>);

impl Events {
    fn expect(&self, expected: HotkeyEvent) {
        match self.0.recv_timeout(Duration::from_secs(2)) {
            Ok(event) => assert_eq!(event, expected),
            Err(_) => panic!("timed out waiting for {expected:?}"),
        }
    }

    fn expect_none(&self, within: Duration) {
        if let Ok(event) = self.0.recv_timeout(within) {
            panic!("unexpected {event:?}");
        }
    }
}

fn start(configuration: HotkeyConfiguration) -> (HotkeyMonitor, Events) {
    let (tx, rx) = mpsc::channel();
    let monitor = HotkeyMonitor::start_with_options(
        configuration,
        HookOptions {
            accept_injected_input: true,
        },
        move |event| {
            let _ = tx.send(event);
        },
    )
    .expect("hook installs");
    (monitor, Events(rx))
}

const F24: u16 = vk::F24;
const F24_SCAN: u16 = 0x76;
const LCTRL_SCAN: u16 = 0x1D;
const RSHIFT_SCAN: u16 = 0x36;

/// Drives the installed hook with injected key events. F24 stands in for
/// Numpad 0 as the push-to-talk key so a failure cannot type into the
/// foreground app; Numpad 0's Num-Lock-off form (VK_INSERT + numpad scan code)
/// is bound to "paste last" to check normalization through the real hook.
#[test]
#[ignore = "installs a global hook and injects keyboard input"]
fn hook_end_to_end_with_injected_input() {
    let configuration = HotkeyConfiguration {
        push_to_talk: HotkeyShortcut::key(F24, &[]),
        toggle_dictation: HotkeyShortcut::key(F24, &[Modifier::Control]),
        paste_last: HotkeyShortcut::key(vk::NUMPAD0, &[]),
        ..HotkeyConfiguration::default()
    };
    let (monitor, events) = start(configuration);

    // Hold: began, auto-repeat swallowed, release ends.
    press(F24, F24_SCAN, false);
    events.expect(HotkeyEvent::PushToTalkBegan);
    assert!(
        !is_down(F24),
        "the hook swallowed F24, so the system never saw it go down"
    );
    press(F24, F24_SCAN, false);
    press(F24, F24_SCAN, false);
    release(F24, F24_SCAN, false);
    events.expect(HotkeyEvent::PushToTalkEnded);

    // Ctrl pressed while holding promotes; releases are quiet.
    press(F24, F24_SCAN, false);
    events.expect(HotkeyEvent::PushToTalkBegan);
    press(vk::LCONTROL, LCTRL_SCAN, false);
    events.expect(HotkeyEvent::PushToTalkPromoted);
    assert!(is_down(vk::LCONTROL), "modifiers are never swallowed");
    release(F24, F24_SCAN, false);
    release(vk::LCONTROL, LCTRL_SCAN, false);
    events.expect_none(Duration::from_millis(150));

    // Ctrl + key toggles.
    press(vk::LCONTROL, LCTRL_SCAN, false);
    press(F24, F24_SCAN, false);
    events.expect(HotkeyEvent::Toggle);
    release(F24, F24_SCAN, false);
    release(vk::LCONTROL, LCTRL_SCAN, false);

    // Double-tap Right Shift.
    for _ in 0..2 {
        press(vk::RSHIFT, RSHIFT_SCAN, false);
        std::thread::sleep(Duration::from_millis(30));
        release(vk::RSHIFT, RSHIFT_SCAN, false);
        std::thread::sleep(Duration::from_millis(60));
    }
    events.expect(HotkeyEvent::ToggleMode);

    // Numpad 0 with Num Lock off arrives as VK_INSERT with the numpad scan code.
    press(vk::INSERT, 0x52, false);
    events.expect(HotkeyEvent::PasteLast);
    assert!(!is_down(vk::INSERT), "swallowed");
    release(vk::INSERT, 0x52, false);

    // Suspended: nothing fires and F24 reaches the system.
    monitor.set_suspended(true);
    std::thread::sleep(Duration::from_millis(50));
    press(F24, F24_SCAN, false);
    std::thread::sleep(Duration::from_millis(50));
    assert!(is_down(F24), "not swallowed while suspended");
    release(F24, F24_SCAN, false);
    events.expect_none(Duration::from_millis(150));
    monitor.set_suspended(false);

    // Updating the configuration cancels an active push-to-talk.
    press(F24, F24_SCAN, false);
    events.expect(HotkeyEvent::PushToTalkBegan);
    monitor.update(HotkeyConfiguration {
        push_to_talk: HotkeyShortcut::key(F24, &[]),
        ..HotkeyConfiguration::default()
    });
    events.expect(HotkeyEvent::PushToTalkCancelled);
    release(F24, F24_SCAN, false);
    events.expect_none(Duration::from_millis(150));
    drop(monitor);
}

/// The 40 ms disambiguation timer runs on the real hook thread.
#[test]
#[ignore = "installs a global hook and injects keyboard input"]
fn modifier_chord_push_to_talk_through_the_hook() {
    let configuration = HotkeyConfiguration {
        push_to_talk: HotkeyShortcut::modifier_chord(&[ModifierRequirement::new(
            Modifier::Control,
            Side::Right,
        )]),
        ..HotkeyConfiguration::default()
    };
    let (_monitor, events) = start(configuration);
    let pressed = Instant::now();
    press(vk::RCONTROL, LCTRL_SCAN, true);
    events.expect(HotkeyEvent::PushToTalkBegan);
    let waited = pressed.elapsed();
    eprintln!("push-to-talk began {waited:?} after Right Ctrl went down");
    assert!(
        waited >= Duration::from_millis(35),
        "began before the disambiguation window: {waited:?}"
    );
    std::thread::sleep(Duration::from_millis(100));
    release(vk::RCONTROL, LCTRL_SCAN, true);
    events.expect(HotkeyEvent::PushToTalkEnded);
}

#[test]
#[ignore = "installs a global hook and injects keyboard input"]
fn records_a_shortcut_through_the_hook() {
    let (monitor, _events) = start(HotkeyConfiguration::default());
    let (tx, rx) = mpsc::channel();
    monitor.record_shortcut(move |result| {
        let _ = tx.send(result);
    });
    std::thread::sleep(Duration::from_millis(50));
    press(vk::LCONTROL, LCTRL_SCAN, false);
    press(F24, F24_SCAN, false);
    let recorded = rx.recv_timeout(Duration::from_secs(2)).expect("recorded");
    release(F24, F24_SCAN, false);
    release(vk::LCONTROL, LCTRL_SCAN, false);
    assert_eq!(
        recorded,
        whisprgo_input::RecordedShortcut::Shortcut(HotkeyShortcut::key(F24, &[Modifier::Control]))
    );
}
