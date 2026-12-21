//! A minimal Win32 editor used as a controlled target by the desktop
//! integration tests (`tests/desktop.rs`): one top-level window with a
//! multi-line EDIT control holding known text and a caret position.
//!
//! ```text
//! test_editor <title> <text> <caret>
//! ```
//!
//! Prints `HWND=<top-level window>`, `EDIT=<edit control>` and
//! `FOREGROUND=<true|false>` once ready, then runs until closed or killed.

use std::io::Write;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow,
    GetMessageW, HMENU, MSG, MoveWindow, PostQuitMessage, RegisterClassW, SW_SHOW, SendMessageW,
    SetForegroundWindow, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_DESTROY,
    WM_SETFOCUS, WM_SIZE, WNDCLASSW, WS_CHILD, WS_EX_CLIENTEDGE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

const ES_MULTILINE: u32 = 0x0004;
const ES_AUTOVSCROLL: u32 = 0x0040;
const ES_WANTRETURN: u32 = 0x1000;
const EM_SETSEL: u32 = 0x00B1;

static EDIT: AtomicIsize = AtomicIsize::new(0);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn edit() -> HWND {
    HWND(EDIT.load(Ordering::Relaxed) as *mut _)
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match message {
            WM_SIZE => {
                let width = (lparam.0 & 0xFFFF) as i32;
                let height = ((lparam.0 >> 16) & 0xFFFF) as i32;
                let _ = MoveWindow(edit(), 0, 0, width, height, true);
                LRESULT(0)
            }
            WM_SETFOCUS => {
                let _ = SetFocus(Some(edit()));
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}

fn main() -> windows::core::Result<()> {
    let arguments: Vec<String> = std::env::args().collect();
    let title = arguments
        .get(1)
        .cloned()
        .unwrap_or_else(|| "WhisprGo Test Editor".into());
    let text = arguments
        .get(2)
        .cloned()
        .unwrap_or_default()
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    let caret: usize = arguments
        .get(3)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("WhisprGoTestEditor"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let title = wide(&title);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("WhisprGoTestEditor"),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            640,
            360,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let text = wide(&text);
        let edit_window = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            PCWSTR(text.as_ptr()),
            WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | WINDOW_STYLE(ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN),
            0,
            0,
            640,
            360,
            Some(window),
            Some(HMENU(1 as _)),
            Some(instance.into()),
            None,
        )?;
        EDIT.store(edit_window.0 as isize, Ordering::Relaxed);
        SendMessageW(
            edit_window,
            EM_SETSEL,
            Some(WPARAM(caret)),
            Some(LPARAM(caret as isize)),
        );
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(Some(edit_window));

        let mut stdout = std::io::stdout();
        let _ = writeln!(stdout, "HWND={}", window.0 as isize);
        let _ = writeln!(stdout, "EDIT={}", edit_window.0 as isize);
        let _ = writeln!(stdout, "FOREGROUND={}", GetForegroundWindow() == window);
        let _ = stdout.flush();

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}
