//! One WhisprGo per Windows session. Starting it again opens Settings in the
//! running instance instead of installing a second keyboard hook.

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
    WaitForSingleObject,
};
use windows::core::w;

pub struct InstanceGuard {
    mutex: HANDLE,
    event: HANDLE,
}

// SAFETY: the handles are only waited on, signalled, or closed.
unsafe impl Send for InstanceGuard {}
unsafe impl Sync for InstanceGuard {}

pub enum Acquired {
    First(InstanceGuard),
    /// Another instance runs; it was asked to show Settings.
    AlreadyRunning,
}

pub fn acquire() -> Acquired {
    unsafe {
        let mutex =
            CreateMutexW(None, true, w!("Local\\com.whisprgo.app.instance")).unwrap_or_default();
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(event) = OpenEventW(
                EVENT_MODIFY_STATE,
                false,
                w!("Local\\com.whisprgo.app.show-settings"),
            ) {
                let _ = SetEvent(event);
                let _ = CloseHandle(event);
            }
            if !mutex.is_invalid() {
                let _ = CloseHandle(mutex);
            }
            return Acquired::AlreadyRunning;
        }
        let event = CreateEventW(
            None,
            false,
            false,
            w!("Local\\com.whisprgo.app.show-settings"),
        )
        .unwrap_or_default();
        Acquired::First(InstanceGuard { mutex, event })
    }
}

impl InstanceGuard {
    /// Calls `on_activate` each time another launch asks to show Settings.
    pub fn listen(&self, on_activate: impl Fn() + Send + 'static) {
        if self.event.is_invalid() {
            return;
        }
        let event = self.event.0 as usize;
        std::thread::Builder::new()
            .name("whisprgo-activation".into())
            .spawn(move || {
                let event = HANDLE(event as *mut core::ffi::c_void);
                while unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 {
                    on_activate();
                }
            })
            .ok();
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.mutex.is_invalid() {
                let _ = CloseHandle(self.mutex);
            }
        }
    }
}
