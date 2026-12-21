//! Where WhisprGo keeps its files on Windows.
//!
//! * `%APPDATA%\WhisprGo` (roaming): settings and Pro profiles.
//! * `%LOCALAPPDATA%\WhisprGo` (machine-local): models, history audio,
//!   DPAPI-protected secrets, logs.

use std::path::PathBuf;

fn env_dir(var: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir)
}

fn ensure(path: PathBuf) -> PathBuf {
    let _ = std::fs::create_dir_all(&path);
    path
}

/// Roaming configuration directory. `WHISPRGO_HOME` overrides both roots (tests, portable use).
pub fn config_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("WHISPRGO_HOME") {
        return ensure(PathBuf::from(home).join("config"));
    }
    ensure(env_dir("APPDATA").join(crate::APP_NAME))
}

/// Machine-local data directory.
pub fn data_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("WHISPRGO_HOME") {
        return ensure(PathBuf::from(home).join("data"));
    }
    ensure(env_dir("LOCALAPPDATA").join(crate::APP_NAME))
}

pub fn settings_file() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn profiles_file() -> PathBuf {
    config_dir().join("profiles.json")
}

/// Root for downloaded models; every model gets an isolated subdirectory.
pub fn models_dir() -> PathBuf {
    ensure(data_dir().join("Models"))
}

pub fn history_dir() -> PathBuf {
    ensure(data_dir().join("History"))
}

pub fn secrets_dir() -> PathBuf {
    ensure(data_dir().join("Secrets"))
}

pub fn logs_dir() -> PathBuf {
    ensure(data_dir().join("Logs"))
}

/// Writes `bytes` to `path` atomically: a sibling temporary file is written,
/// flushed, and renamed over the destination.
pub fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp-{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
        std::process::id()
    ));
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}
