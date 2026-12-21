//! Low-level keyboard hook that recognizes WhisprGo's global shortcuts.
//!
//! The hook runs on a dedicated thread with its own message loop. The hook
//! callbacks only normalize the key, run the platform-independent state
//! machine (`machine.rs`), and decide whether to swallow the event; events are
//! delivered to `on_event` right after the callback returned, from the same
//! thread's message loop, so a slow consumer can never make Windows drop the
//! hook for exceeding `LowLevelHooksTimeout`.

mod keys;
mod machine;

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::anyhow;
use whisprgo_core::hotkey::vk;
use whisprgo_core::{HotkeyConfiguration, HotkeyShortcut};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, KillTimer,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_TIMER, WM_USER, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use self::machine::Engine;
use crate::win;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyEvent {
    PushToTalkBegan,
    PushToTalkEnded,
    /// Push-to-talk ended in a way that must discard the recording (for
    /// example another key was typed into the chord, or the hook was reset).
    PushToTalkCancelled,
    /// The toggle shortcut was completed while push-to-talk was recording
    /// (e.g. Ctrl pressed while holding Numpad 0). The same recording continues
    /// hands-free instead of restarting.
    PushToTalkPromoted,
    Toggle,
    ToggleMode,
    CycleProfile,
    PasteLast,
}

/// Result of [`HotkeyMonitor::record_shortcut`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordedShortcut {
    Shortcut(HotkeyShortcut),
    /// Esc was pressed or recording was cancelled.
    Cancelled,
}

/// Options for [`HotkeyMonitor::start_with_options`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HookOptions {
    /// Also act on input injected by other programs (`SendInput`). Off in
    /// the app: remapping tools and remote-control software inject input that
    /// must not trigger dictation. Tests turn it on to drive the real hook.
    /// WhisprGo's own synthesized input is ignored either way.
    pub accept_injected_input: bool,
}

/// Owns the hook thread. Dropping it unhooks and joins the thread.
pub struct HotkeyMonitor {
    commands: mpsc::Sender<Command>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

type EventCallback = Arc<dyn Fn(HotkeyEvent) + Send + Sync>;
type RecordCallback = Box<dyn FnOnce(RecordedShortcut) + Send>;

enum Command {
    Update(HotkeyConfiguration),
    Record(RecordCallback),
    CancelRecording,
    Suspend(bool),
    Stop,
}

const WM_HOOK_COMMAND: u32 = WM_APP + 0x57;
const WM_HOOK_FLUSH: u32 = WM_APP + 0x58;

/// Swallowed shortcut keys that are still physically held, across monitors.
/// Their key-down never reached the system, so `GetAsyncKeyState` cannot see
/// them; delivery waits for them to be released.
static HELD_SWALLOWED_KEYS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn held_swallowed_keys() -> usize {
    HELD_SWALLOWED_KEYS.load(Ordering::Relaxed)
}

impl HotkeyMonitor {
    /// Installs the hook on a dedicated thread with its own message loop.
    /// `on_event` runs on the hook thread and must return quickly (it should
    /// only forward the event, e.g. through a channel).
    pub fn start(
        configuration: HotkeyConfiguration,
        on_event: impl Fn(HotkeyEvent) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        Self::start_with_options(configuration, HookOptions::default(), on_event)
    }

    /// [`start`](Self::start) with explicit [`HookOptions`].
    pub fn start_with_options(
        configuration: HotkeyConfiguration,
        options: HookOptions,
        on_event: impl Fn(HotkeyEvent) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let on_event: EventCallback = Arc::new(on_event);
        let (command_tx, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("whisprgo-hotkeys".into())
            .spawn(move || hook_thread(configuration, options, on_event, command_rx, ready_tx))?;
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                commands: command_tx,
                thread_id,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("the shortcut thread stopped during startup"))
            }
        }
    }

    /// Replaces the shortcuts. Resets chord state; an active push-to-talk is cancelled.
    pub fn update(&self, configuration: HotkeyConfiguration) {
        self.send(Command::Update(configuration));
    }

    /// Captures the next shortcut the user presses instead of acting on it
    /// (Settings → Shortcuts). Keys pressed while recording are swallowed.
    /// `on_recorded` runs on the hook thread once.
    ///
    /// The first non-modifier key (or mouse middle/side button) records
    /// `HotkeyShortcut::Key` with the modifiers held at that moment (any
    /// side); pressing only modifiers records a sided
    /// `HotkeyShortcut::ModifierChord` once they are all released; Esc alone
    /// cancels. Starting a new recording cancels the previous one.
    pub fn record_shortcut(&self, on_recorded: impl FnOnce(RecordedShortcut) + Send + 'static) {
        self.send(Command::Record(Box::new(on_recorded)));
    }

    /// Ends an active recording; its callback receives `Cancelled`.
    pub fn cancel_recording(&self) {
        self.send(Command::CancelRecording);
    }

    /// While suspended no shortcut fires and nothing is swallowed.
    pub fn set_suspended(&self, suspended: bool) {
        self.send(Command::Suspend(suspended));
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_HOOK_COMMAND, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for HotkeyMonitor {
    fn drop(&mut self) {
        self.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            // Dropped from `on_event` on the hook thread itself: it stops after
            // the current message; joining here would deadlock.
            if unsafe { GetCurrentThreadId() } != self.thread_id {
                let _ = thread.join();
            }
        }
    }
}

// ---- hook thread ----------------------------------------------------------

struct HookThread {
    engine: Engine,
    on_event: EventCallback,
    on_recorded: Option<RecordCallback>,
    keyboard_hook: HHOOK,
    mouse_hook: Option<HHOOK>,
    mouse_hook_failed: bool,
    module: Option<HINSTANCE>,
    timer: usize,
    armed_deadline: Option<Instant>,
    accept_injected: bool,
    thread_id: u32,
    flush_posted: bool,
}

thread_local! {
    static HOOK: RefCell<Option<HookThread>> = const { RefCell::new(None) };
}

/// Runs `f` on this thread's hook state. `None` if there is none, or if the
/// state is already borrowed (a re-entrant hook call), in which case callers
/// let the event pass.
fn with_state<R>(f: impl FnOnce(&mut HookThread) -> R) -> Option<R> {
    HOOK.with(|cell| {
        cell.try_borrow_mut()
            .ok()
            .and_then(|mut state| state.as_mut().map(f))
    })
}

fn hook_thread(
    configuration: HotkeyConfiguration,
    options: HookOptions,
    on_event: EventCallback,
    commands: mpsc::Receiver<Command>,
    ready: mpsc::Sender<anyhow::Result<u32>>,
) {
    let thread_id = unsafe { GetCurrentThreadId() };
    let mut message = MSG::default();
    unsafe {
        // Creates this thread's message queue before anyone posts to it.
        let _ = PeekMessageW(&mut message, None, WM_USER, WM_USER, PM_NOREMOVE);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let module = unsafe { GetModuleHandleW(None) }
        .ok()
        .map(|module| HINSTANCE(module.0));
    let keyboard_hook =
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) } {
            Ok(hook) => hook,
            Err(error) => {
                let _ = ready.send(Err(anyhow!(
                    "Windows could not install the keyboard hook: {error}"
                )));
                return;
            }
        };
    HOOK.with(|cell| {
        *cell.borrow_mut() = Some(HookThread {
            engine: Engine::new(configuration),
            on_event,
            on_recorded: None,
            keyboard_hook,
            mouse_hook: None,
            mouse_hook_failed: false,
            module,
            timer: 0,
            armed_deadline: None,
            accept_injected: options.accept_injected_input,
            thread_id,
            flush_posted: false,
        });
    });
    with_state(HookThread::sync_mouse_hook);
    let _ = ready.send(Ok(thread_id));

    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 == 0 || result.0 == -1 {
            break;
        }
        // Outputs of hook callbacks that ran inside GetMessageW go out first,
        // so a recording finishes before a queued command replaces it.
        flush();
        match message.message {
            WM_HOOK_COMMAND => {
                if !process_commands(&commands) {
                    break;
                }
            }
            WM_HOOK_FLUSH => {}
            WM_TIMER if message.hwnd.0.is_null() => {
                with_state(|state| state.on_timer(message.wParam.0));
            }
            _ => unsafe {
                DispatchMessageW(&message);
            },
        }
        flush();
    }

    let state = HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(mut state) = state {
        unsafe {
            let _ = UnhookWindowsHookEx(state.keyboard_hook);
            if let Some(hook) = state.mouse_hook.take() {
                let _ = UnhookWindowsHookEx(hook);
            }
            if state.timer != 0 {
                let _ = KillTimer(None, state.timer);
            }
        }
        HELD_SWALLOWED_KEYS.store(0, Ordering::Relaxed);
        if let Some(callback) = state.on_recorded.take() {
            guarded(move || callback(RecordedShortcut::Cancelled));
        }
    }
}

/// Applies queued commands. False when the thread must stop.
fn process_commands(commands: &mpsc::Receiver<Command>) -> bool {
    while let Ok(command) = commands.try_recv() {
        match command {
            Command::Stop => return false,
            Command::Update(configuration) => {
                with_state(|state| state.engine.update(configuration));
            }
            Command::Suspend(suspended) => {
                with_state(|state| state.engine.set_suspended(suspended));
            }
            Command::Record(callback) => {
                let previous = with_state(|state| {
                    state.engine.begin_recording();
                    state.on_recorded.replace(callback)
                })
                .flatten();
                if let Some(previous) = previous {
                    guarded(move || previous(RecordedShortcut::Cancelled));
                }
            }
            Command::CancelRecording => {
                with_state(|state| state.engine.cancel_recording());
            }
        }
        flush();
    }
    true
}

/// Delivers pending events and syncs the timer, mouse hook and mask key.
fn flush() {
    let Some((events, recorded, on_event)) = with_state(|state| {
        state.flush_posted = false;
        let events = state.engine.take_events();
        let recorded = state
            .engine
            .take_recorded()
            .and_then(|result| state.on_recorded.take().map(|callback| (callback, result)));
        if state.engine.take_mask_request() {
            send_mask_key();
        }
        state.sync_timer();
        state.sync_mouse_hook();
        HELD_SWALLOWED_KEYS.store(state.engine.held_swallowed_keys(), Ordering::Relaxed);
        (events, recorded, state.on_event.clone())
    }) else {
        return;
    };
    for event in events {
        guarded(|| on_event(event));
    }
    if let Some((callback, result)) = recorded {
        guarded(move || callback(result));
    }
}

fn guarded(f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        log::error!("a shortcut callback panicked");
    }
}

impl HookThread {
    /// Called after every key the engine saw, inside the hook callback.
    fn after_input(&mut self) {
        HELD_SWALLOWED_KEYS.store(self.engine.held_swallowed_keys(), Ordering::Relaxed);
        let needs_flush = self.engine.has_output()
            || self.engine.deadline() != self.armed_deadline
            || self.engine.wants_mouse() != self.mouse_hook.is_some() && !self.mouse_hook_failed;
        if needs_flush && !self.flush_posted {
            self.flush_posted = true;
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_HOOK_FLUSH, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn on_timer(&mut self, timer: usize) {
        if timer != self.timer {
            return;
        }
        unsafe {
            let _ = KillTimer(None, self.timer);
        }
        self.timer = 0;
        self.armed_deadline = None;
        self.engine.tick(Instant::now());
    }

    fn sync_timer(&mut self) {
        let deadline = self.engine.deadline();
        if deadline == self.armed_deadline {
            return;
        }
        self.armed_deadline = deadline;
        unsafe {
            match deadline {
                Some(deadline) => {
                    let wait = deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis();
                    let wait = u32::try_from(wait).unwrap_or(u32::MAX).max(1);
                    self.timer = SetTimer(None, self.timer, wait, None);
                }
                None if self.timer != 0 => {
                    let _ = KillTimer(None, self.timer);
                    self.timer = 0;
                }
                None => {}
            }
        }
    }

    fn sync_mouse_hook(&mut self) {
        let wanted = self.engine.wants_mouse();
        match self.mouse_hook {
            None if wanted && !self.mouse_hook_failed => {
                match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), self.module, 0) } {
                    Ok(hook) => self.mouse_hook = Some(hook),
                    Err(error) => {
                        self.mouse_hook_failed = true;
                        log::warn!("Windows could not install the mouse hook: {error}");
                    }
                }
            }
            Some(hook) if !wanted => {
                unsafe {
                    let _ = UnhookWindowsHookEx(hook);
                }
                self.mouse_hook = None;
            }
            _ => {}
        }
        if !wanted {
            self.mouse_hook_failed = false;
        }
    }
}

fn send_mask_key() {
    let inputs = [
        win::keyboard_input(keys::MASK_KEY, 0, KEYBD_EVENT_FLAGS(0)),
        win::keyboard_input(keys::MASK_KEY, 0, KEYEVENTF_KEYUP),
    ];
    if !win::send_inputs(&inputs) {
        log::debug!("the menu mask key could not be sent");
    }
}

fn key_is_down(code: u16) -> bool {
    (unsafe { GetAsyncKeyState(i32::from(code)) }) < 0
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let message = wparam.0 as u32;
        if catch_unwind(AssertUnwindSafe(|| on_keyboard(message, info))).unwrap_or(false) {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn on_keyboard(message: u32, info: &KBDLLHOOKSTRUCT) -> bool {
    let down = match message {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return false,
    };
    if info.dwExtraInfo == win::SYNTHETIC_INPUT_TAG {
        return false;
    }
    let injected = info.flags.0 & LLKHF_INJECTED.0 != 0;
    let extended = info.flags.0 & LLKHF_EXTENDED.0 != 0;
    let Some(key) = keys::normalize(info.vkCode, info.scanCode, extended) else {
        return false;
    };
    with_state(|state| {
        if injected && !state.accept_injected {
            return false;
        }
        if down {
            state
                .engine
                .release_stale_modifiers(|code| code == key || key_is_down(code));
        }
        let swallow = state.engine.handle(key, down, Instant::now());
        state.after_input();
        swallow
    })
    .unwrap_or(false)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let message = wparam.0 as u32;
    if code == HC_ACTION as i32
        && lparam.0 != 0
        && matches!(
            message,
            WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP
        )
    {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if catch_unwind(AssertUnwindSafe(|| on_mouse(message, info))).unwrap_or(false) {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn on_mouse(message: u32, info: &MSLLHOOKSTRUCT) -> bool {
    let (key, down) = match message {
        WM_MBUTTONDOWN => (vk::MBUTTON, true),
        WM_MBUTTONUP => (vk::MBUTTON, false),
        _ => {
            let button = match (info.mouseData >> 16) as u16 {
                1 => vk::XBUTTON1,
                2 => vk::XBUTTON2,
                _ => return false,
            };
            (button, message == WM_XBUTTONDOWN)
        }
    };
    if info.dwExtraInfo == win::SYNTHETIC_INPUT_TAG {
        return false;
    }
    let injected = info.flags & LLMHF_INJECTED != 0;
    with_state(|state| {
        if injected && !state.accept_injected {
            return false;
        }
        let swallow = state.engine.handle(key, down, Instant::now());
        state.after_input();
        swallow
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn monitor_is_send_and_sync() {
        assert_send_sync::<HotkeyMonitor>();
    }

    #[test]
    fn starts_and_stops_cleanly() {
        let monitor =
            HotkeyMonitor::start(HotkeyConfiguration::default(), |_| {}).expect("hook installs");
        monitor.update(HotkeyConfiguration::default());
        monitor.set_suspended(true);
        monitor.set_suspended(false);
        let (tx, rx) = mpsc::channel();
        monitor.record_shortcut(move |result| {
            let _ = tx.send(result);
        });
        monitor.cancel_recording();
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(RecordedShortcut::Cancelled)
        );
        drop(monitor);
    }

    #[test]
    fn dropping_while_recording_cancels_the_recording() {
        let monitor =
            HotkeyMonitor::start(HotkeyConfiguration::default(), |_| {}).expect("hook installs");
        let (tx, rx) = mpsc::channel();
        monitor.record_shortcut(move |result| {
            let _ = tx.send(result);
        });
        drop(monitor);
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(RecordedShortcut::Cancelled)
        );
    }
}
