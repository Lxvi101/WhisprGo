//! Small Win32 helpers shared by the hook, delivery, and context modules.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowTextW;
use windows::core::{PCWSTR, w};

/// `dwExtraInfo` of every input event WhisprGo synthesizes (ASCII "WHISPRGO",
/// like the Mac `SyntheticEventTag`). The hook never interprets these.
pub(crate) const SYNTHETIC_INPUT_TAG: usize = 0x5748_4953_5052_474F_u64 as usize;

pub(crate) fn hwnd(value: isize) -> HWND {
    HWND(value as *mut c_void)
}

pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub(crate) fn keyboard_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: SYNTHETIC_INPUT_TAG,
            },
        },
    }
}

/// Sends all `inputs` as one uninterrupted batch. False if Windows rejected
/// any of them (another desktop is active, or the batch was blocked).
pub(crate) fn send_inputs(inputs: &[INPUT]) -> bool {
    if inputs.is_empty() {
        return true;
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    sent as usize == inputs.len()
}

pub(crate) fn window_title(window: HWND) -> Option<String> {
    let mut buffer = [0u16; 512];
    let length = unsafe { GetWindowTextW(window, &mut buffer) };
    let title = String::from_utf16_lossy(&buffer[..length.max(0) as usize])
        .trim()
        .to_string();
    (!title.is_empty()).then_some(title)
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct TokenInfo {
    elevated: Option<bool>,
    integrity: Option<u32>,
}

fn token_info(process: HANDLE) -> Result<TokenInfo, windows::core::Error> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    let token = OwnedHandle(token);

    let mut info = TokenInfo::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0u32;
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        )
    }
    .is_ok()
    {
        info.elevated = Some(elevation.TokenIsElevated != 0);
    }

    let mut buffer = [0u64; 16];
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            &mut length,
        )
    }
    .is_ok()
    {
        let label = unsafe { &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
        let sid = label.Label.Sid;
        unsafe {
            let count = GetSidSubAuthorityCount(sid);
            if !count.is_null() && *count > 0 {
                let rid = GetSidSubAuthority(sid, u32::from(*count - 1));
                if !rid.is_null() {
                    info.integrity = Some(*rid);
                }
            }
        }
    }
    Ok(info)
}

fn own_token() -> TokenInfo {
    static OWN: OnceLock<TokenInfo> = OnceLock::new();
    *OWN.get_or_init(|| token_info(unsafe { GetCurrentProcess() }).unwrap_or_default())
}

/// What WhisprGo can learn about another process without special rights.
#[derive(Clone, Debug, Default)]
pub(crate) struct ProcessDetails {
    pub path: Option<PathBuf>,
    token: TokenInfo,
    access_denied: bool,
}

impl ProcessDetails {
    pub(crate) fn query(process_id: u32) -> Self {
        let mut details = Self::default();
        let process =
            match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) } {
                Ok(handle) => OwnedHandle(handle),
                Err(error) => {
                    details.access_denied = error.code() == ERROR_ACCESS_DENIED.to_hresult();
                    return details;
                }
            };

        let mut buffer = vec![0u16; 1024];
        let mut length = buffer.len() as u32;
        if unsafe {
            QueryFullProcessImageNameW(
                process.0,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buffer.as_mut_ptr()),
                &mut length,
            )
        }
        .is_ok()
        {
            details.path = Some(PathBuf::from(String::from_utf16_lossy(
                &buffer[..length as usize],
            )));
        }

        match token_info(process.0) {
            Ok(token) => details.token = token,
            Err(error) => details.access_denied = error.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
        details
    }

    pub(crate) fn executable(&self) -> Option<String> {
        self.path
            .as_ref()?
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }

    /// File description from the version resource, else the executable stem.
    pub(crate) fn friendly_name(&self) -> Option<String> {
        let path = self.path.as_ref()?;
        file_description(path).or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
    }

    /// Windows (UIPI) blocks synthetic input and UI Automation into processes
    /// with a higher integrity level than WhisprGo's.
    pub(crate) fn blocks_input(&self) -> bool {
        let own = own_token();
        if let (Some(target), Some(own)) = (self.token.integrity, own.integrity)
            && target > own
        {
            return true;
        }
        if own.elevated == Some(true) {
            return false;
        }
        self.token.elevated == Some(true) || self.access_denied
    }
}

fn file_description(path: &Path) -> Option<String> {
    let file = wide_path(path);
    let file = PCWSTR(file.as_ptr());
    let size = unsafe { GetFileVersionInfoSizeW(file, None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    unsafe { GetFileVersionInfoW(file, None, size, data.as_mut_ptr().cast()) }.ok()?;

    let mut pointer: *mut c_void = std::ptr::null_mut();
    let mut length = 0u32;
    let mut languages = Vec::new();
    if unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            w!("\\VarFileInfo\\Translation"),
            &mut pointer,
            &mut length,
        )
    }
    .as_bool()
        && !pointer.is_null()
    {
        let pairs =
            unsafe { std::slice::from_raw_parts(pointer as *const u16, (length / 2) as usize) };
        for [language, code_page] in pairs.as_chunks::<2>().0 {
            languages.push(format!("{language:04x}{code_page:04x}"));
        }
    }
    languages.extend(["040904b0", "040904e4", "04090000"].map(String::from));

    for language in languages {
        let key = wide(&format!("\\StringFileInfo\\{language}\\FileDescription"));
        let found = unsafe {
            VerQueryValueW(
                data.as_ptr().cast(),
                PCWSTR(key.as_ptr()),
                &mut pointer,
                &mut length,
            )
        };
        if found.as_bool() && !pointer.is_null() && length > 0 {
            let text =
                unsafe { std::slice::from_raw_parts(pointer as *const u16, length as usize) };
            let text = String::from_utf16_lossy(text);
            let text = text.trim_end_matches('\0').trim();
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_own_process() {
        let details = ProcessDetails::query(std::process::id());
        let executable = details.executable().expect("own executable");
        assert!(
            executable.to_ascii_lowercase().ends_with(".exe"),
            "{executable}"
        );
        assert!(details.friendly_name().is_some());
        assert!(!details.blocks_input(), "a process never blocks itself");
    }

    #[test]
    fn reads_file_description_of_system_binaries() {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let explorer = Path::new(&windir).join("explorer.exe");
        let description = file_description(&explorer).expect("explorer.exe has a version resource");
        assert!(!description.is_empty());
    }
}
