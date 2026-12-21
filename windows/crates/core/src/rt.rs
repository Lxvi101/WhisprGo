//! The process-wide Tokio runtime for network and blocking work.
//!
//! GPUI drives the UI with its own executor. Anything that needs Tokio
//! (reqwest, timers, file I/O) is spawned here; the returned `JoinHandle` is a
//! plain future that GPUI tasks can await.

use std::future::Future;
use std::sync::LazyLock;

use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinHandle;

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("whisprgo-rt")
        .enable_all()
        .build()
        .expect("Tokio runtime")
});

pub fn handle() -> Handle {
    RUNTIME.handle().clone()
}

pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    RUNTIME.spawn(future)
}

pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    RUNTIME.spawn_blocking(work)
}

/// Runs a future to completion from synchronous code (CLI entry points, tests).
/// Must not be called from inside the runtime.
pub fn block_on<F: Future>(future: F) -> F::Output {
    RUNTIME.block_on(future)
}
