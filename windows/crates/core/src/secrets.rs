//! Secrets (API keys, the ChatGPT session) protected with Windows DPAPI.
//!
//! Each secret is a file under `%LOCALAPPDATA%\WhisprGo\Secrets` whose content
//! is `CryptProtectData` output bound to the current Windows user. This is the
//! Windows counterpart of the Mac app's Keychain items; Credential Manager is
//! not used because its 2.5 KB blob limit is too small for ChatGPT tokens.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};

/// Well-known secret names.
pub mod name {
    pub const OPENAI_API_KEY: &str = "openai-api-key";
    pub const GOOGLE_API_KEY: &str = "google-api-key";
    pub const CHATGPT_SESSION: &str = "chatgpt-session";
}

const ENTROPY: &[u8] = b"com.whisprgo.app/secrets/v1";

fn path_for(name: &str) -> Result<PathBuf> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid secret name");
    }
    Ok(crate::paths::secrets_dir().join(format!("{name}.bin")))
}

/// Stores `value`, replacing any previous value.
pub fn save(name: &str, value: &[u8]) -> Result<()> {
    let path = path_for(name)?;
    let protected = dpapi::protect(value).context("Windows could not protect the secret")?;
    crate::paths::write_atomic(&path, &protected).context("Could not write the secret")
}

pub fn save_string(name: &str, value: &str) -> Result<()> {
    save(name, value.as_bytes())
}

/// Reads a secret. Returns `None` when it is missing or cannot be decrypted
/// (for example after a profile migration to another machine).
pub fn load(name: &str) -> Option<Vec<u8>> {
    let path = path_for(name).ok()?;
    let protected = std::fs::read(path).ok()?;
    match dpapi::unprotect(&protected) {
        Ok(value) => Some(value),
        Err(error) => {
            log::warn!("Secret {name} could not be decrypted: {error}");
            None
        }
    }
}

pub fn load_string(name: &str) -> Option<String> {
    let value = String::from_utf8(load(name)?).ok()?;
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub fn delete(name: &str) -> Result<()> {
    let path = path_for(name)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub fn exists(name: &str) -> bool {
    load(name).is_some()
}

pub fn openai_api_key() -> Option<String> {
    std::env::var("WHISPRGO_OPENAI_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .or_else(|| load_string(name::OPENAI_API_KEY))
}

pub fn google_api_key() -> Option<String> {
    std::env::var("WHISPRGO_GOOGLE_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .or_else(|| load_string(name::GOOGLE_API_KEY))
}

#[cfg(windows)]
mod dpapi {
    use anyhow::{Result, anyhow};
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr() as *mut u8,
        }
    }

    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI returned a LocalAlloc'd buffer of `cbData` bytes.
        unsafe {
            let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            let _ = LocalFree(Some(HLOCAL(out.pbData as *mut core::ffi::c_void)));
            bytes
        }
    }

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plain);
        let entropy = blob(super::ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(
                &input,
                windows::core::w!("WhisprGo"),
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
            .map_err(|e| anyhow!(e))?;
        }
        Ok(take(out))
    }

    pub fn unprotect(protected: &[u8]) -> Result<Vec<u8>> {
        let input = blob(protected);
        let entropy = blob(super::ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
            .map_err(|e| anyhow!(e))?;
        }
        Ok(take(out))
    }
}

#[cfg(not(windows))]
mod dpapi {
    pub fn protect(plain: &[u8]) -> anyhow::Result<Vec<u8>> {
        Ok(plain.to_vec())
    }
    pub fn unprotect(protected: &[u8]) -> anyhow::Result<Vec<u8>> {
        Ok(protected.to_vec())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("whisprgo-secrets-{}", std::process::id()));
        // SAFETY: tests in this crate do not read WHISPRGO_HOME concurrently with other env writes.
        unsafe { std::env::set_var("WHISPRGO_HOME", &dir) };
        super::save_string("unit-test", "sk-test").unwrap();
        assert_eq!(super::load_string("unit-test").as_deref(), Some("sk-test"));
        super::delete("unit-test").unwrap();
        assert!(super::load("unit-test").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
