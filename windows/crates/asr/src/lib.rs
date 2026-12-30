//! On-device transcription for WhisprGo on Windows (sherpa-onnx, CPU).
//!
//! API CONTRACT (the app codes against these signatures; keep them stable).
//!
//! * [`store`]: download, verify, locate, and remove model files. Each model
//!   lives in its own directory under `whisprgo_core::paths::models_dir()`.
//! * [`runtime::TranscriptionRuntime`]: keeps exactly one local model resident,
//!   prepares (load → warm up, never downloading) and serializes inference.
//!
//! Packaging: sherpa-onnx is linked dynamically. `sherpa-onnx-c-api.dll` and
//! `onnxruntime.dll` must sit next to the executable (Cargo copies them into
//! `target/<profile>/`). Windows ships an older, incompatible
//! `System32\onnxruntime.dll`, so the copy beside the executable is required,
//! not just one on `PATH`.

mod cpu;
mod engine;
mod planner;
mod progress;
pub mod runtime;
mod sources;
pub mod store;

pub use runtime::{RuntimeError, TranscriptionRuntime};
