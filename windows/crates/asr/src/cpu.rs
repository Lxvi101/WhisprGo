//! Small Windows helpers: CPU topology and paths sherpa-onnx can open.

use std::path::Path;

/// Physical cores (not SMT threads), falling back to half the logical count.
pub(crate) fn physical_cores() -> usize {
    physical_cores_from_os().unwrap_or_else(|| {
        let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
        (logical / 2).max(1)
    })
}

#[cfg(windows)]
fn physical_cores_from_os() -> Option<usize> {
    use windows::Win32::System::SystemInformation::{
        GetLogicalProcessorInformation, RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
    };

    let mut length = 0u32;
    // The first call reports the buffer size it needs.
    let _ = unsafe { GetLogicalProcessorInformation(None, &mut length) };
    let entry = size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
    if length == 0 {
        return None;
    }
    let mut buffer =
        vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); (length as usize).div_ceil(entry)];
    unsafe { GetLogicalProcessorInformation(Some(buffer.as_mut_ptr()), &mut length) }.ok()?;
    let filled = (length as usize / entry).min(buffer.len());
    let cores = buffer[..filled]
        .iter()
        .filter(|info| info.Relationship == RelationProcessorCore)
        .count();
    (cores > 0).then_some(cores)
}

#[cfg(not(windows))]
fn physical_cores_from_os() -> Option<usize> {
    None
}

/// A path string sherpa-onnx can open. Its C API takes narrow strings; on
/// Windows, non-ASCII characters (a user name like "Jürgen" in
/// `%LOCALAPPDATA%`) do not survive that, so such paths are passed in their
/// 8.3 short form, which is plain ASCII.
pub(crate) fn loader_path(path: &Path) -> anyhow::Result<String> {
    let text = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("model path {} is not valid Unicode", path.display()))?;
    if text.is_ascii() {
        return Ok(text.to_owned());
    }
    short_path(path).ok_or_else(|| {
        anyhow::anyhow!(
            "the model path {} contains non-ASCII characters and has no short (8.3) name; \
             set WHISPRGO_HOME to an ASCII-only folder",
            path.display()
        )
    })
}

#[cfg(windows)]
fn short_path(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;
    use windows::core::PCWSTR;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let needed = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), None) };
    if needed == 0 {
        return None;
    }
    let mut buffer = vec![0u16; needed as usize];
    let written = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buffer)) } as usize;
    if written == 0 || written >= buffer.len() {
        return None;
    }
    let short = String::from_utf16(&buffer[..written]).ok()?;
    short.is_ascii().then_some(short)
}

#[cfg(not(windows))]
fn short_path(_: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_some_physical_cores() {
        let cores = physical_cores();
        let logical = std::thread::available_parallelism().unwrap().get();
        assert!(cores >= 1 && cores <= logical, "{cores} of {logical}");
    }

    #[test]
    fn ascii_paths_pass_through() {
        let path = Path::new(r"C:\Users\someone\AppData\Local\WhisprGo\Models\x\tokens.txt");
        assert_eq!(loader_path(path).unwrap(), path.to_str().unwrap());
    }
}
