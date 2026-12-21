//! Microphone capture for WhisprGo on Windows.
//!
//! API CONTRACT (the app codes against these signatures; keep them stable):
//!
//! * [`devices`]: WASAPI capture endpoint enumeration, Bluetooth detection,
//!   route selection, and device-change notifications.
//! * [`capture::AudioCapture`]: 16 kHz mono `f32` capture with an atomic level
//!   meter, an atomic idle gate for "keep microphone active", a five-minute
//!   cap, integrity checks, and a pause detector for Pro drafts.
//! * [`wav`]: 16-bit PCM WAV encode/decode (history, uploads).
//! * [`media`]: decode any audio/video file to 16 kHz mono `f32` (CLI).
//! * [`resample`]: the streaming resampler used by all of the above.

pub mod capture;
mod com;
pub mod devices;
pub mod level;
pub mod media;
pub mod resample;
mod stream;
pub mod wav;

pub use capture::{AudioCapture, Recording};
pub use devices::{AudioInputRoute, DeviceWatcher, Transport};
pub use level::AudioLevel;

/// Every buffer this crate hands out is 16 kHz mono `f32` in `[-1, 1]`.
pub const SAMPLE_RATE: u32 = 16_000;
