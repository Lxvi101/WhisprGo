//! Delivering text to the app the dictation started in.

mod clipboard;

use std::time::{Duration, Instant};

use whisprgo_core::InsertionMethod;
use whisprgo_core::hotkey::vk;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, MapVirtualKeyW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowThreadProcessId, IsWindow,
};
use windows::core::BOOL;

use crate::win::{self, ProcessDetails};

/// The window that had keyboard focus when recording started. Captured before
/// recording so transient windows (call controls, screen-sharing bars,
/// WhisprGo's own overlay) cannot steal the insertion target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsertionTarget {
    /// Foreground top-level window (HWND as isize).
    pub window: isize,
    /// Focused child window from GetGUIThreadInfo, if any.
    pub focus: Option<isize>,
    pub process_id: u32,
    /// Friendly application name (file description, else exe stem).
    pub app_name: Option<String>,
    /// Executable file name, such as "WINWORD.EXE".
    pub executable: Option<String>,
    /// The target runs elevated while WhisprGo does not: Windows (UIPI) blocks
    /// synthetic input into it, so text can only be copied.
    pub blocked_by_elevation: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyReason {
    NoTarget,
    TargetChanged,
    PasteFailed,
    Elevated,
}

/// Exactly one outcome per delivery, always shown to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Typed as Unicode keystrokes.
    Typed {
        app_name: Option<String>,
    },
    /// Pasted with Ctrl+V; the previous clipboard is restored after one second
    /// if nothing else changed it.
    Pasted {
        app_name: Option<String>,
    },
    /// Left on the clipboard for a manual Ctrl+V.
    Copied(CopyReason),
    /// Nothing to deliver (empty text).
    Ignored,
    Failed(String),
}

impl Delivery {
    /// One short line for the on-screen notice.
    pub fn notice(&self) -> Option<String> {
        Some(match self {
            Self::Typed { app_name } => app_name
                .as_ref()
                .map_or("Typed".into(), |n| format!("Typed into {n}")),
            Self::Pasted { app_name } => app_name
                .as_ref()
                .map_or("Pasted".into(), |n| format!("Pasted into {n}")),
            Self::Copied(CopyReason::NoTarget) => {
                "Copied · No window was focused · Press Ctrl+V".into()
            }
            Self::Copied(CopyReason::TargetChanged) => {
                "Copied · You switched apps · Press Ctrl+V".into()
            }
            Self::Copied(CopyReason::PasteFailed) => {
                "Copied · Automatic paste failed · Press Ctrl+V".into()
            }
            Self::Copied(CopyReason::Elevated) => {
                "Copied · That app runs as administrator · Press Ctrl+V".into()
            }
            Self::Ignored => return None,
            Self::Failed(message) => message.clone(),
        })
    }

    pub fn error_message(&self) -> Option<&str> {
        match self {
            Self::Failed(message) => Some(message),
            _ => None,
        }
    }

    pub fn is_copied(&self) -> bool {
        matches!(self, Self::Copied(_))
    }
}

/// Snapshot of the current foreground window and focus. Returns `None` when
/// no window has focus or the foreground window belongs to WhisprGo itself.
pub fn capture_target() -> Option<InsertionTarget> {
    let window = unsafe { GetForegroundWindow() };
    if window.0.is_null() {
        return None;
    }
    let own = unsafe { GetCurrentProcessId() };
    let mut owner = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
    if owner == own {
        return None;
    }
    target_for_window(window.0 as isize).filter(|target| target.process_id != own)
}

/// Describes a specific top-level window (HWND as isize) as an insertion
/// target, whether or not it is in front. `None` if the window is gone.
/// Unlike [`capture_target`] this does not exclude WhisprGo's own windows.
pub fn target_for_window(window: isize) -> Option<InsertionTarget> {
    let handle = win::hwnd(window);
    if !unsafe { IsWindow(Some(handle)) }.as_bool() {
        return None;
    }
    let mut process_id = 0u32;
    let thread_id = unsafe { GetWindowThreadProcessId(handle, Some(&mut process_id)) };
    if thread_id == 0 {
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let focus = unsafe { GetGUIThreadInfo(thread_id, &mut info) }
        .ok()
        .and_then(|()| (!info.hwndFocus.0.is_null()).then_some(info.hwndFocus.0 as isize));

    let mut process = ProcessDetails::query(process_id);
    // Store apps draw inside ApplicationFrameHost.exe; the app itself owns a
    // child window of the frame.
    if process
        .executable()
        .is_some_and(|exe| exe.eq_ignore_ascii_case("ApplicationFrameHost.exe"))
        && let Some(hosted) = hosted_app_process(handle, process_id)
    {
        process_id = hosted;
        process = ProcessDetails::query(hosted);
    }

    Some(InsertionTarget {
        window,
        focus,
        process_id,
        app_name: process.friendly_name(),
        executable: process.executable(),
        blocked_by_elevation: process.blocks_input(),
    })
}

fn hosted_app_process(frame: HWND, frame_process: u32) -> Option<u32> {
    struct Search {
        frame_process: u32,
        found: Option<u32>,
    }
    unsafe extern "system" fn visit(child: HWND, lparam: LPARAM) -> BOOL {
        let search = unsafe { &mut *(lparam.0 as *mut Search) };
        let mut process = 0u32;
        unsafe { GetWindowThreadProcessId(child, Some(&mut process)) };
        if process != 0 && process != search.frame_process {
            search.found = Some(process);
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut search = Search {
        frame_process,
        found: None,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(frame),
            Some(visit),
            LPARAM(&mut search as *mut Search as isize),
        );
    }
    search.found
}

/// How long delivery waits for the user to let go of modifier keys and the
/// push-to-talk key before sending synthetic input anyway.
const KEY_RELEASE_TIMEOUT: Duration = Duration::from_millis(600);
const CLIPBOARD_RESTORE_DELAY: Duration = Duration::from_secs(1);
const TYPE_BATCH_CHARACTERS: usize = 64;
const TYPE_BATCH_PAUSE: Duration = Duration::from_millis(4);

/// Delivers `text`. Blocking (it may wait for modifier keys to be released
/// and for the paste to be consumed); call it off the UI thread.
///
/// * The foreground window must still be `target.window`; otherwise the text
///   is copied (`TargetChanged`). WhisprGo never brings another window forward.
/// * `InsertionMethod::Paste`: clipboard + Ctrl+V, restoring the previous
///   clipboard after one second if it still holds our text.
/// * `InsertionMethod::Type`: `SendInput` with `KEYEVENTF_UNICODE`.
pub fn deliver(text: &str, target: Option<&InsertionTarget>, method: InsertionMethod) -> Delivery {
    if text.is_empty() {
        return Delivery::Ignored;
    }
    let Some(target) = target else {
        return copy_for_manual_paste(text, CopyReason::NoTarget);
    };
    if !is_foreground(target) {
        return copy_for_manual_paste(text, CopyReason::TargetChanged);
    }
    if target.blocked_by_elevation {
        return copy_for_manual_paste(text, CopyReason::Elevated);
    }
    wait_for_keys_released(KEY_RELEASE_TIMEOUT);
    if !is_foreground(target) {
        return copy_for_manual_paste(text, CopyReason::TargetChanged);
    }
    match method {
        InsertionMethod::Paste => paste(text, target),
        InsertionMethod::Type => type_text(text, target),
    }
}

/// Puts `text` on the clipboard (Unicode text).
pub fn copy_to_clipboard(text: &str) -> anyhow::Result<()> {
    clipboard::copy_text(text)
}

fn is_foreground(target: &InsertionTarget) -> bool {
    unsafe { GetForegroundWindow() }.0 as isize == target.window
}

fn copy_for_manual_paste(text: &str, reason: CopyReason) -> Delivery {
    match clipboard::copy_text(text) {
        Ok(()) => Delivery::Copied(reason),
        Err(error) => {
            log::warn!("could not copy the transcript: {error:#}");
            Delivery::Failed("The transcript could not be copied. It is saved in History.".into())
        }
    }
}

const HELD_KEYS: [u16; 8] = [
    vk::LSHIFT,
    vk::RSHIFT,
    vk::LCONTROL,
    vk::RCONTROL,
    vk::LMENU,
    vk::RMENU,
    vk::LWIN,
    vk::RWIN,
];

/// Waits until Ctrl/Alt/Shift/Win and any swallowed shortcut key (such as a
/// held Numpad 0) are released so they cannot combine with synthetic input.
fn wait_for_keys_released(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let held = HELD_KEYS
            .iter()
            .any(|code| unsafe { GetAsyncKeyState(i32::from(*code)) } < 0)
            || crate::hook::held_swallowed_keys() > 0;
        if !held {
            return;
        }
        if Instant::now() >= deadline {
            log::debug!("keys still held after {timeout:?}; delivering anyway");
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn scan_code(code: u16) -> u16 {
    unsafe { MapVirtualKeyW(u32::from(code), MAPVK_VK_TO_VSC) as u16 }
}

fn paste(text: &str, target: &InsertionTarget) -> Delivery {
    let session = match clipboard::prepare_paste(text) {
        Ok(session) => session,
        Err(error) => {
            log::warn!("could not prepare the clipboard for pasting: {error:#}");
            return Delivery::Failed("Text could not be copied for automatic insertion.".into());
        }
    };
    let control_scan = scan_code(vk::LCONTROL);
    let v_scan = scan_code(0x56);
    let inputs = [
        win::keyboard_input(vk::LCONTROL, control_scan, KEYBD_EVENT_FLAGS(0)),
        win::keyboard_input(0x56, v_scan, KEYBD_EVENT_FLAGS(0)),
        win::keyboard_input(0x56, v_scan, KEYEVENTF_KEYUP),
        win::keyboard_input(vk::LCONTROL, control_scan, KEYEVENTF_KEYUP),
    ];
    if !win::send_inputs(&inputs) {
        log::warn!(
            "Ctrl+V could not be sent: {}",
            windows::core::Error::from_thread()
        );
        // Keep the transcript on the clipboard (without the history opt-out)
        // for a manual paste.
        drop(session);
        return copy_for_manual_paste(text, CopyReason::PasteFailed);
    }
    // Editors consume Ctrl+V asynchronously; the one-second window covers
    // them without delaying delivery.
    session.restore_after(CLIPBOARD_RESTORE_DELAY);
    Delivery::Pasted {
        app_name: target.app_name.clone(),
    }
}

fn type_text(text: &str, target: &InsertionTarget) -> Delivery {
    let strokes = keystrokes(text);
    let mut batch: Vec<INPUT> = Vec::with_capacity(TYPE_BATCH_CHARACTERS * 4);
    for (index, group) in strokes.chunks(TYPE_BATCH_CHARACTERS).enumerate() {
        if index > 0 {
            std::thread::sleep(TYPE_BATCH_PAUSE);
            if !is_foreground(target) {
                return copy_for_manual_paste(text, CopyReason::TargetChanged);
            }
        }
        batch.clear();
        batch.extend(group.iter().flatten().map(|stroke| stroke.input()));
        if !win::send_inputs(&batch) {
            log::warn!(
                "typing could not be sent: {}",
                windows::core::Error::from_thread()
            );
            return copy_for_manual_paste(text, CopyReason::PasteFailed);
        }
    }
    Delivery::Typed {
        app_name: target.app_name.clone(),
    }
}

/// One synthetic key event of typed text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stroke {
    /// `KEYEVENTF_UNICODE` with one UTF-16 code unit.
    Unicode { unit: u16, up: bool },
    /// A virtual key (Enter, Tab).
    Key { code: u16, up: bool },
}

impl Stroke {
    fn input(self) -> INPUT {
        match self {
            Self::Unicode { unit, up } => {
                let flags = if up {
                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                } else {
                    KEYEVENTF_UNICODE
                };
                win::keyboard_input(0, unit, flags)
            }
            Self::Key { code, up } => {
                let flags = if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                };
                win::keyboard_input(code, scan_code(code), flags)
            }
        }
    }
}

/// Key events for `text`, grouped per character so a batch never splits a
/// surrogate pair. Line breaks (`\n`, `\r\n`, `\r`) press Enter, `\t` presses
/// Tab, and other control characters are dropped.
fn keystrokes(text: &str) -> Vec<Vec<Stroke>> {
    let key = |code| {
        vec![
            Stroke::Key { code, up: false },
            Stroke::Key { code, up: true },
        ]
    };
    let mut strokes = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' => {
                chars.next_if_eq(&'\n');
                strokes.push(key(vk::RETURN));
            }
            '\n' => strokes.push(key(vk::RETURN)),
            '\t' => strokes.push(key(vk::TAB)),
            c if c.is_control() => {}
            c => {
                let mut buffer = [0u16; 2];
                let group = c
                    .encode_utf16(&mut buffer)
                    .iter()
                    .flat_map(|unit| {
                        [
                            Stroke::Unicode {
                                unit: *unit,
                                up: false,
                            },
                            Stroke::Unicode {
                                unit: *unit,
                                up: true,
                            },
                        ]
                    })
                    .collect();
                strokes.push(group);
            }
        }
    }
    strokes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keystrokes_cover_unicode_and_line_breaks() {
        let strokes = keystrokes("a\r\nb\tc\u{7}é😀\rd\n");
        let flat: Vec<Stroke> = strokes.iter().flatten().copied().collect();
        let down_up = |unit| {
            [
                Stroke::Unicode { unit, up: false },
                Stroke::Unicode { unit, up: true },
            ]
        };
        let key = |code| {
            [
                Stroke::Key { code, up: false },
                Stroke::Key { code, up: true },
            ]
        };
        let mut expected = Vec::new();
        expected.extend(down_up('a' as u16));
        expected.extend(key(vk::RETURN));
        expected.extend(down_up('b' as u16));
        expected.extend(key(vk::TAB));
        expected.extend(down_up('c' as u16));
        expected.extend(down_up('é' as u16));
        expected.extend(down_up(0xD83D));
        expected.extend(down_up(0xDE00));
        expected.extend(key(vk::RETURN));
        expected.extend(down_up('d' as u16));
        expected.extend(key(vk::RETURN));
        assert_eq!(flat, expected);
        // The emoji's surrogate pair is one group.
        assert_eq!(strokes.iter().filter(|group| group.len() == 4).count(), 1);
    }

    #[test]
    fn delivery_outcomes_without_input() {
        assert_eq!(deliver("", None, InsertionMethod::Paste), Delivery::Ignored);
        assert_eq!(target_for_window(0x7FFF_0001), None, "not a window");
    }

    #[test]
    fn notices() {
        assert_eq!(
            Delivery::Pasted {
                app_name: Some("Notepad".into())
            }
            .notice()
            .as_deref(),
            Some("Pasted into Notepad")
        );
        assert_eq!(Delivery::Ignored.notice(), None);
        assert!(Delivery::Copied(CopyReason::Elevated).is_copied());
    }

    /// Touches the real clipboard (restored afterwards). Run with
    /// `cargo test -p whisprgo-input -- --ignored --test-threads=1`.
    #[test]
    #[ignore = "uses the desktop clipboard"]
    fn clipboard_round_trip_and_restore() {
        let original = clipboard::current_snapshot_for_test().expect("open clipboard");

        // Plain copy round trip.
        copy_to_clipboard("WhisprGo ✓ round trip 😀").expect("copy");
        assert_eq!(
            clipboard::current_text_for_test().unwrap().as_deref(),
            Some("WhisprGo ✓ round trip 😀")
        );

        // Multi-format content survives a paste session and is restored.
        let html = clipboard::register_format_for_test("HTML Format");
        let previous_text: Vec<u8> = "previous"
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_ne_bytes)
            .collect();
        clipboard::write_items_for_test(&[
            (13, previous_text.clone()),
            (html, b"<b>previous</b>\0".to_vec()),
        ])
        .expect("write test content");
        let session = clipboard::prepare_paste("dictated text").expect("prepare paste");
        assert_eq!(
            clipboard::current_text_for_test().unwrap().as_deref(),
            Some("dictated text")
        );
        session.restore_after(Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(
            clipboard::current_text_for_test().unwrap().as_deref(),
            Some("previous")
        );
        let restored = clipboard::current_snapshot_for_test().unwrap();
        assert_eq!(
            clipboard::snapshot_bytes(&restored, html).as_deref(),
            Some(&b"<b>previous</b>\0"[..])
        );

        // Not restored when someone else changed the clipboard meanwhile.
        let session = clipboard::prepare_paste("dictated again").expect("prepare paste");
        session.restore_after(Duration::from_secs(60));
        let user_text: Vec<u8> = "user copied this"
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_ne_bytes)
            .collect();
        clipboard::write_items_for_test(&[(13, user_text)]).unwrap();
        clipboard::restore_pending_now();
        assert_eq!(
            clipboard::current_text_for_test().unwrap().as_deref(),
            Some("user copied this")
        );

        // Manual-paste outcomes leave the transcript on the clipboard.
        assert_eq!(
            deliver("no target", None, InsertionMethod::Paste),
            Delivery::Copied(CopyReason::NoTarget)
        );
        assert_eq!(
            clipboard::current_text_for_test().unwrap().as_deref(),
            Some("no target")
        );
        let elsewhere = InsertionTarget {
            window: 0x7FFF_0001,
            focus: None,
            process_id: 1,
            app_name: None,
            executable: None,
            blocked_by_elevation: false,
        };
        assert_eq!(
            deliver("switched", Some(&elsewhere), InsertionMethod::Type),
            Delivery::Copied(CopyReason::TargetChanged)
        );
        assert_eq!(
            clipboard::current_text_for_test().unwrap().as_deref(),
            Some("switched")
        );

        // Two pastes in a row restore the content from before the first.
        clipboard::write_items_for_test(&[(13, previous_text)]).unwrap();
        clipboard::prepare_paste("first")
            .unwrap()
            .restore_after(Duration::from_secs(60));
        clipboard::prepare_paste("second")
            .unwrap()
            .restore_after(Duration::from_secs(60));
        clipboard::restore_pending_now();
        assert_eq!(
            clipboard::current_text_for_test().unwrap().as_deref(),
            Some("previous")
        );

        let _ = clipboard::write_items_for_test(&[]);
        if let Ok(clipboard) = clipboard::Clipboard::open() {
            let _ = clipboard.restore(&original);
        }
        eprintln!(
            "restored the original clipboard formats: {:?}",
            original.formats()
        );
    }

    #[test]
    #[ignore = "reads the current foreground window"]
    fn captures_foreground_target() {
        let target = capture_target();
        eprintln!("foreground target: {target:#?}");
        if let Some(target) = target {
            assert_ne!(target.process_id, std::process::id());
            assert!(target.executable.is_some());
            assert_eq!(
                target_for_window(target.window).map(|t| t.window),
                Some(target.window)
            );
        }
    }
}
