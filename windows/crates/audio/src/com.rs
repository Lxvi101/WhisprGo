//! Small COM and Win32 helpers shared by the capture, device and media code.

use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

/// Joins the multithreaded apartment for the lifetime of the guard. If the
/// thread already lives in a single-threaded apartment (a UI thread), that
/// apartment is used as is and nothing is uninitialized on drop.
pub(crate) struct ComApartment {
    owned: bool,
}

impl ComApartment {
    pub(crate) fn enter() -> windows::core::Result<Self> {
        // SAFETY: plain COM initialization; balanced in Drop when it succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(Self { owned: false });
        }
        hr.ok()?;
        Ok(Self { owned: true })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: balances the successful CoInitializeEx above on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// An owned Win32 event handle that may be shared across threads.
pub(crate) struct Event(HANDLE);

// SAFETY: event handles are process-wide kernel objects; Win32 event calls are
// thread safe.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub(crate) fn new(manual_reset: bool) -> windows::core::Result<Self> {
        // SAFETY: creates an unnamed event with default security.
        let handle = unsafe { CreateEventW(None, manual_reset, false, None)? };
        Ok(Self(handle))
    }

    pub(crate) fn handle(&self) -> HANDLE {
        self.0
    }

    pub(crate) fn set(&self) {
        // SAFETY: the handle is valid for the lifetime of self.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Reads a property as a string (any PROPVARIANT type PropVariantToString handles).
pub(crate) fn property_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: standard property store access; the PROPVARIANT is cleared and
    // the allocated string freed before returning.
    unsafe {
        let mut value = store.GetValue(key).ok()?;
        let text = PropVariantToStringAlloc(&value).ok().map(|p| {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            s
        });
        let _ = PropVariantClear(&mut value);
        text.filter(|s| !s.is_empty())
    }
}

/// Converts a CoTaskMem-allocated wide string to a Rust string and frees it.
pub(crate) fn take_pwstr(p: windows::core::PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: p is a valid, NUL-terminated, CoTaskMem-allocated string.
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}
