//! Global shortcuts, text delivery, and UI Automation context for WhisprGo.
//!
//! API CONTRACT (the app codes against these signatures; keep them stable):
//!
//! * [`hook::HotkeyMonitor`]: a `WH_KEYBOARD_LL` (+ `WH_MOUSE_LL` for side
//!   buttons) hook on its own thread that turns the configured shortcuts into
//!   [`hook::HotkeyEvent`]s and swallows the trigger keys.
//! * [`inject`]: deliver text to the app the dictation started in (paste or
//!   type), or leave it on the clipboard, with exactly one reported outcome.
//! * [`context`]: bounded UI Automation read of the text around the caret.

pub mod context;
pub mod hook;
pub mod inject;
mod win;

pub use hook::{HookOptions, HotkeyEvent, HotkeyMonitor, RecordedShortcut};
pub use inject::{CopyReason, Delivery, InsertionTarget};
