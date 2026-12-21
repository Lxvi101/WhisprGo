//! Launch at sign-in through the per-user `Run` key.

use anyhow::{Context as _, Result};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegDeleteValueW,
    RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::core::{PCWSTR, w};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: PCWSTR = w!("WhisprGo");

/// Command line registered for sign-in: the current executable, started
/// without opening Settings.
fn command_line() -> Result<String> {
    let exe = std::env::current_exe().context("Could not locate WhisprGo.exe")?;
    Ok(format!("\"{}\" --background", exe.display()))
}

pub fn is_enabled() -> bool {
    let mut size = 0u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE_NAME,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
        .is_ok()
    }
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    let mut key = HKEY::default();
    unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_SET_VALUE, &mut key) }
        .ok()
        .context("Could not open the Windows startup list")?;
    let result = if enabled {
        let wide: Vec<u16> = command_line()?
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
        unsafe { RegSetValueExW(key, VALUE_NAME, None, REG_SZ, Some(bytes)) }
            .ok()
            .context("Could not add WhisprGo to startup apps")
    } else {
        let status = unsafe { RegDeleteValueW(key, VALUE_NAME) };
        if status.is_ok() || status == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            status
                .ok()
                .context("Could not remove WhisprGo from startup apps")
        }
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    result
}

/// Re-registers the current path when the app moved (for example after an
/// update) so sign-in keeps launching the right executable.
pub fn refresh_if_enabled() {
    if is_enabled()
        && let Err(error) = set_enabled(true)
    {
        log::warn!("Could not refresh the startup entry: {error:#}");
    }
}
