//! Small Win32 helpers for windows GPUI creates.

use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, HWND_TOPMOST, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT,
};

pub fn hwnd_of(window: &Window) -> Option<isize> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut core::ffi::c_void)
}

/// Topmost, never activated, ignored by the mouse, absent from Alt+Tab.
pub fn make_overlay(raw: isize) {
    unsafe {
        let hwnd = hwnd(raw);
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let extra =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let style = style | extra.0 as isize;
        // GPUI draws through DirectComposition (WS_EX_NOREDIRECTIONBITMAP).
        // Layered + transparent makes the window ignore the mouse; calling
        // SetLayeredWindowAttributes would switch DWM back to an (empty)
        // redirection bitmap and draw a black box, so it is not called.
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style);
        // GPUI creates pop-ups as captioned overlapped windows; a caption makes
        // DWM draw a 1 px top edge and a drop shadow around the transparent
        // area. A plain pop-up has neither.
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_STYLE, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_CAPTION,
            WS_POPUP, WS_THICKFRAME,
        };
        let base = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let base = (base & !((WS_CAPTION | WS_THICKFRAME).0 as isize)) | WS_POPUP.0 as isize;
        SetWindowLongPtrW(hwnd, GWL_STYLE, base);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        // No Windows 11 border or rounded frame around the pill.
        use windows::Win32::Graphics::Dwm::{
            DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
            DwmSetWindowAttribute,
        };
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&none as *const u32).cast(), 4);
        let corner = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&corner) as u32,
        );
    }
}

/// Work area (physical pixels) of the monitor the user is working on: the
/// foreground window's monitor, else the one under the cursor.
pub fn active_work_area() -> RECT {
    unsafe {
        let foreground = GetForegroundWindow();
        let monitor = if !foreground.is_invalid() {
            MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST)
        } else {
            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST)
        };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        }
    }
}

/// Places the window at `(x, y)` with `width`×`height` physical pixels and
/// shows it without activating it.
pub fn show_at(raw: isize, x: i32, y: i32, width: i32, height: i32) {
    unsafe {
        let hwnd = hwnd(raw);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

pub fn hide(raw: isize) {
    unsafe {
        let _ = ShowWindow(hwnd(raw), SW_HIDE);
    }
}

fn personalize_flag(name: windows::core::PCWSTR) -> Option<u32> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    result.is_ok().then_some(value)
}

/// Whether Windows apps use the dark theme.
pub fn system_uses_dark_theme() -> bool {
    personalize_flag(windows::core::w!("AppsUseLightTheme")) == Some(0)
}

/// Whether the taskbar (and so the tray) is light. Defaults to dark, which
/// is the Windows 11 default for the taskbar.
pub fn taskbar_uses_light_theme() -> bool {
    personalize_flag(windows::core::w!("SystemUsesLightTheme")) == Some(1)
}

/// Opens a URL or `ms-settings:` page with the shell.
pub fn open_uri(uri: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        ShellExecuteW(
            None,
            windows::core::w!("open"),
            windows::core::PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}
