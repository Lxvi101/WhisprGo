//! Platform-neutral building blocks shared by every WhisprGo crate on Windows:
//! dictation modes, the model catalog, persisted settings, the shortcut model,
//! Pro profiles, DPAPI-protected secrets, and the shared Tokio runtime.

pub mod catalog;
pub mod context;
pub mod hotkey;
pub mod latency;
pub mod mode;
pub mod paths;
pub mod profiles;
pub mod rt;
pub mod sanitizer;
pub mod secrets;
pub mod settings;

pub use catalog::{ModelCatalog, ModelTier, TranscriptionBackend, TranscriptionModel};
pub use context::ContextSnapshot;
pub use hotkey::{HotkeyAction, HotkeyConfiguration, HotkeyShortcut};
pub use latency::{DictationLatency, DictationTranscriptionResult};
pub use mode::{DictationMode, ProModeEngine};
pub use profiles::{ProProfile, ProProfileStore};
pub use settings::{InsertionMethod, Settings};

/// Stable application identifier, used for logs, secrets, and the autostart entry.
pub const APP_ID: &str = "com.whisprgo.app";
pub const APP_NAME: &str = "WhisprGo";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_REPOSITORY: &str = "Lxvi101/WhisprGo";
