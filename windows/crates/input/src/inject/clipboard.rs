//! Clipboard access for delivery: snapshot, write, and conditional restore.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use parking_lot::Mutex;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::{PCWSTR, w};

const CF_TEXT: u32 = 1;
const CF_OEMTEXT: u32 = 7;
const CF_UNICODETEXT: u32 = 13;

/// Upper bound for a clipboard snapshot. Anything larger is restored only
/// partially (the formats that fit, in clipboard order).
const SNAPSHOT_BYTE_LIMIT: usize = 64 * 1024 * 1024;

struct Formats {
    exclude_from_monitoring: u32,
    can_include_in_history: u32,
    can_upload_to_cloud: u32,
    session: u32,
}

fn formats() -> &'static Formats {
    static FORMATS: OnceLock<Formats> = OnceLock::new();
    FORMATS.get_or_init(|| unsafe {
        Formats {
            exclude_from_monitoring: RegisterClipboardFormatW(w!(
                "ExcludeClipboardContentFromMonitorProcessing"
            )),
            can_include_in_history: RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
            can_upload_to_cloud: RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")),
            session: RegisterClipboardFormatW(w!("WhisprGo.PasteSession")),
        }
    })
}

/// Formats whose data is not an HGLOBAL (GDI handles, owner-drawn, private
/// handle ranges) and cannot be copied byte for byte. Windows synthesizes the
/// common ones (bitmap, metafile) from the DIB / enhanced formats it keeps.
fn is_copyable(format: u32) -> bool {
    !matches!(
        format,
        2 | 3 | 9 | 14 | 0x80 | 0x82 | 0x83 | 0x8E | 0x0200..=0x03FF
    )
}

/// Every copyable format of the clipboard at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    items: Vec<(u32, Vec<u8>)>,
}

impl Snapshot {
    #[cfg(test)]
    pub(crate) fn formats(&self) -> Vec<u32> {
        self.items.iter().map(|(format, _)| *format).collect()
    }
}

/// An open clipboard, owned by a temporary message-only window. Closed and
/// the window destroyed on drop (the data stays on the clipboard).
pub(crate) struct Clipboard {
    owner: HWND,
}

impl Clipboard {
    /// Opens the clipboard, retrying for a few hundred milliseconds while
    /// another application holds it.
    pub(crate) fn open() -> anyhow::Result<Self> {
        let owner = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .context("could not create the clipboard owner window")?;
        let started = Instant::now();
        let mut attempt = 0u64;
        loop {
            if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                return Ok(Self { owner });
            }
            if started.elapsed() > Duration::from_millis(400) {
                let error = windows::core::Error::from_thread();
                unsafe {
                    let _ = DestroyWindow(owner);
                }
                return Err(anyhow!(
                    "the clipboard is in use by another application ({error})"
                ));
            }
            attempt += 1;
            std::thread::sleep(Duration::from_millis(5 * attempt.min(8)));
        }
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        let mut available = Vec::new();
        let mut format = 0;
        loop {
            format = unsafe { EnumClipboardFormats(format) };
            if format == 0 {
                break;
            }
            available.push(format);
        }
        let has_unicode_text = available.contains(&CF_UNICODETEXT);
        let session = formats().session;
        let mut items = Vec::new();
        let mut total = 0usize;
        for format in available {
            // Text in the legacy code pages is synthesized from Unicode text.
            if !is_copyable(format) || format == session {
                continue;
            }
            if has_unicode_text && (format == CF_TEXT || format == CF_OEMTEXT) {
                continue;
            }
            let Some(bytes) = self.bytes(format, SNAPSHOT_BYTE_LIMIT - total) else {
                continue;
            };
            total += bytes.len();
            items.push((format, bytes));
        }
        Snapshot { items }
    }

    fn bytes(&self, format: u32, limit: usize) -> Option<Vec<u8>> {
        let handle = unsafe { GetClipboardData(format) }.ok()?;
        let memory = HGLOBAL(handle.0);
        let size = unsafe { GlobalSize(memory) };
        if size == 0 || size > limit {
            return None;
        }
        let pointer = unsafe { GlobalLock(memory) };
        if pointer.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(pointer as *const u8, size) }.to_vec();
        unsafe {
            let _ = GlobalUnlock(memory);
        }
        Some(bytes)
    }

    pub(crate) fn text(&self) -> Option<String> {
        let bytes = self.bytes(CF_UNICODETEXT, SNAPSHOT_BYTE_LIMIT)?;
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_ne_bytes(*pair))
            .take_while(|u| *u != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    }

    fn session(&self) -> Option<u64> {
        let bytes = self.bytes(formats().session, 64)?;
        Some(u64::from_ne_bytes(bytes.get(..8)?.try_into().ok()?))
    }

    fn empty(&self) -> anyhow::Result<()> {
        unsafe { EmptyClipboard() }.context("could not empty the clipboard")
    }

    fn set_bytes(&self, format: u32, bytes: &[u8]) -> anyhow::Result<()> {
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
            let pointer = GlobalLock(memory);
            if pointer.is_null() {
                let _ = GlobalFree(Some(memory));
                return Err(anyhow!("could not lock clipboard memory"));
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer as *mut u8, bytes.len());
            let _ = GlobalUnlock(memory);
            if let Err(error) = SetClipboardData(format, Some(HANDLE(memory.0))) {
                let _ = GlobalFree(Some(memory));
                return Err(anyhow!("could not set clipboard format {format}: {error}"));
            }
        }
        Ok(())
    }

    fn set_text(&self, text: &str) -> anyhow::Result<()> {
        let bytes: Vec<u8> = text
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_ne_bytes)
            .collect();
        self.set_bytes(CF_UNICODETEXT, &bytes)
    }

    /// Keeps the current content out of Windows clipboard history (Win+V),
    /// cloud clipboard sync, and clipboard-monitoring tools.
    fn mark_transient(&self) {
        let formats = formats();
        let zero = 0u32.to_ne_bytes();
        for format in [
            formats.exclude_from_monitoring,
            formats.can_include_in_history,
            formats.can_upload_to_cloud,
        ] {
            if format != 0 && self.set_bytes(format, &zero).is_err() {
                log::debug!("could not set clipboard history format {format}");
            }
        }
    }

    pub(crate) fn restore(&self, snapshot: &Snapshot) -> anyhow::Result<()> {
        self.empty()?;
        for (format, bytes) in &snapshot.items {
            if let Err(error) = self.set_bytes(*format, bytes) {
                log::debug!("clipboard restore skipped a format: {error}");
            }
        }
        // The restored content is already in the user's clipboard history.
        if !snapshot.items.is_empty() {
            self.mark_transient();
        }
        Ok(())
    }

    fn owns(&self, pending: &PendingRestore) -> bool {
        if unsafe { GetClipboardSequenceNumber() } == pending.sequence {
            return true;
        }
        self.session() == Some(pending.session)
            && self.text().as_deref() == Some(pending.text.as_str())
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
            let _ = DestroyWindow(self.owner);
        }
    }
}

struct PendingRestore {
    id: u64,
    snapshot: Snapshot,
    sequence: u32,
    session: u64,
    text: String,
}

static PENDING_RESTORE: Mutex<Option<PendingRestore>> = Mutex::new(None);
static NEXT_RESTORE_ID: AtomicU64 = AtomicU64::new(1);

/// Our text on the clipboard for one Ctrl+V, plus what to put back afterwards.
pub(crate) struct PasteSession {
    snapshot: Snapshot,
    sequence: u32,
    session: u64,
    text: String,
}

impl PasteSession {
    /// Restores the previous clipboard after `delay` on a background thread,
    /// unless something else changed the clipboard in the meantime.
    pub(crate) fn restore_after(self, delay: Duration) {
        let id = NEXT_RESTORE_ID.fetch_add(1, Ordering::Relaxed);
        *PENDING_RESTORE.lock() = Some(PendingRestore {
            id,
            snapshot: self.snapshot,
            sequence: self.sequence,
            session: self.session,
            text: self.text,
        });
        let spawned = std::thread::Builder::new()
            .name("whisprgo-clipboard-restore".into())
            .spawn(move || {
                std::thread::sleep(delay);
                restore_pending(Some(id));
            });
        if spawned.is_err() {
            restore_pending(Some(id));
        }
    }
}

/// Restores the pending snapshot if it is still ours. `id` limits this to
/// one specific paste; `None` restores whatever is pending.
fn restore_pending(id: Option<u64>) {
    let pending = {
        let mut guard = PENDING_RESTORE.lock();
        if guard
            .as_ref()
            .is_none_or(|pending| id.is_some_and(|id| id != pending.id))
        {
            return;
        }
        guard.take()
    };
    let Some(pending) = pending else { return };
    match Clipboard::open() {
        Ok(clipboard) => {
            if clipboard.owns(&pending)
                && let Err(error) = clipboard.restore(&pending.snapshot)
            {
                log::warn!("could not restore the previous clipboard: {error:#}");
            }
        }
        Err(error) => log::warn!("could not restore the previous clipboard: {error:#}"),
    }
}

fn new_session_id() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    RandomState::new().hash_one((COUNTER.fetch_add(1, Ordering::Relaxed), Instant::now()))
}

/// Saves the current clipboard and replaces it with `text`, marked as
/// transient so it stays out of clipboard history.
pub(crate) fn prepare_paste(text: &str) -> anyhow::Result<PasteSession> {
    // A paste less than a second ago still has the user's clipboard pending:
    // keep that snapshot rather than snapshotting our own previous text.
    let previous = PENDING_RESTORE.lock().take();
    let clipboard = match Clipboard::open() {
        Ok(clipboard) => clipboard,
        Err(error) => {
            if let Some(previous) = previous {
                *PENDING_RESTORE.lock() = Some(previous);
            }
            return Err(error);
        }
    };
    let snapshot = match previous {
        Some(previous) if clipboard.owns(&previous) => previous.snapshot,
        _ => clipboard.snapshot(),
    };
    let session = new_session_id();
    let written = clipboard
        .empty()
        .and_then(|()| clipboard.set_text(text))
        .and_then(|()| clipboard.set_bytes(formats().session, &session.to_ne_bytes()));
    if let Err(error) = written {
        let _ = clipboard.restore(&snapshot);
        return Err(error);
    }
    clipboard.mark_transient();
    drop(clipboard);
    Ok(PasteSession {
        snapshot,
        sequence: unsafe { GetClipboardSequenceNumber() },
        session,
        text: text.to_string(),
    })
}

/// Leaves `text` on the clipboard as ordinary (history-visible) Unicode text.
/// Cancels a pending restore: the user is expected to paste this text.
pub(crate) fn copy_text(text: &str) -> anyhow::Result<()> {
    PENDING_RESTORE.lock().take();
    let clipboard = Clipboard::open()?;
    clipboard.empty()?;
    clipboard.set_text(text)
}

#[cfg(test)]
pub(crate) fn restore_pending_now() {
    restore_pending(None);
}

#[cfg(test)]
pub(crate) fn write_items_for_test(items: &[(u32, Vec<u8>)]) -> anyhow::Result<()> {
    let clipboard = Clipboard::open()?;
    clipboard.restore(&Snapshot {
        items: items.to_vec(),
    })
}

#[cfg(test)]
pub(crate) fn current_snapshot_for_test() -> anyhow::Result<Snapshot> {
    Ok(Clipboard::open()?.snapshot())
}

#[cfg(test)]
pub(crate) fn current_text_for_test() -> anyhow::Result<Option<String>> {
    Ok(Clipboard::open()?.text())
}

#[cfg(test)]
pub(crate) fn snapshot_bytes(snapshot: &Snapshot, format: u32) -> Option<Vec<u8>> {
    snapshot
        .items
        .iter()
        .find(|(f, _)| *f == format)
        .map(|(_, bytes)| bytes.clone())
}

#[cfg(test)]
pub(crate) fn register_format_for_test(name: &str) -> u32 {
    let name = crate::win::wide(name);
    unsafe { RegisterClipboardFormatW(PCWSTR(name.as_ptr())) }
}
