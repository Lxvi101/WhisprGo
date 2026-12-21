//! A small file logger: `%LOCALAPPDATA%\WhisprGo\Logs\WhisprGo.log`, rotated
//! at 2 MB. Debug builds also print to stderr. `WHISPRGO_LOG=debug|trace`
//! raises the level. Transcripts, prompts, and keys are never logged.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;

use log::{LevelFilter, Log, Metadata, Record};
use parking_lot::Mutex;

const ROTATE_BYTES: u64 = 2 * 1024 * 1024;

struct Logger {
    file: Mutex<Option<File>>,
    path: PathBuf,
    level: LevelFilter,
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level && is_ours(metadata.target())
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} {:<5} {}: {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            record.level(),
            record.target(),
            record.args()
        );
        if cfg!(debug_assertions) {
            eprint!("{line}");
        }
        let mut file = self.file.lock();
        if let Some(handle) = file.as_mut() {
            let _ = handle.write_all(line.as_bytes());
            if handle
                .metadata()
                .map(|m| m.len() > ROTATE_BYTES)
                .unwrap_or(false)
            {
                *file = None;
                let _ = std::fs::rename(&self.path, self.path.with_extension("old.log"));
                *file = open(&self.path);
            }
        }
    }

    fn flush(&self) {
        if let Some(file) = self.file.lock().as_mut() {
            let _ = file.flush();
        }
    }
}

/// Our crates log at the configured level; dependencies only warnings.
fn is_ours(target: &str) -> bool {
    target.starts_with("whisprgo") || target.starts_with("WhisprGo")
}

fn open(path: &PathBuf) -> Option<File> {
    OpenOptions::new().create(true).append(true).open(path).ok()
}

pub fn init() {
    let dir = whisprgo_core::paths::logs_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("WhisprGo.log");
    let level = match std::env::var("WHISPRGO_LOG").as_deref() {
        Ok("trace") => LevelFilter::Trace,
        Ok("debug") => LevelFilter::Debug,
        Ok("warn") => LevelFilter::Warn,
        _ if cfg!(debug_assertions) => LevelFilter::Debug,
        _ => LevelFilter::Info,
    };
    let logger = Logger {
        file: Mutex::new(open(&path)),
        path,
        level,
    };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(level);
    }
    std::panic::set_hook(Box::new(|info| {
        log::error!("panic: {info}");
        log::logger().flush();
    }));
}
