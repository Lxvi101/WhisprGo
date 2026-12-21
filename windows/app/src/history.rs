//! The latest 50 dictations: 16 kHz mono WAV files plus a compact JSON
//! manifest under `%LOCALAPPDATA%\WhisprGo\History`.
//!
//! All disk work runs on one low-priority worker thread, and only after text
//! has been delivered, so history never competes with inference or insertion.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MAXIMUM_ENTRY_COUNT: usize = 50;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub id: Uuid,
    pub created_at: DateTime<Utc>,
    /// Recording length in seconds.
    pub duration: f64,
    pub audio_file_name: String,
    pub transcript: String,
    pub model_id: String,
    pub model_name: String,
    /// Seconds from release to delivered text.
    pub latency: Option<f64>,
    pub error_message: Option<String>,
}

/// What a new entry records.
pub struct NewEntry {
    pub samples: Arc<Vec<f32>>,
    pub transcript: String,
    pub model_id: String,
    pub model_name: String,
    pub duration: Duration,
    pub latency: Option<Duration>,
    pub error_message: Option<String>,
}

enum Job {
    Add(NewEntry),
    Update {
        id: Uuid,
        transcript: String,
        model_id: String,
        model_name: String,
        latency: Option<Duration>,
        error_message: Option<String>,
    },
    Remove(Uuid),
    Clear,
}

/// Shared, cheap-to-clone handle. Readers get the in-memory entry list;
/// `on_change` is invoked from the worker thread after every change.
#[derive(Clone)]
pub struct DictationHistory {
    entries: Arc<Mutex<Vec<HistoryEntry>>>,
    jobs: Sender<Job>,
    root: PathBuf,
}

impl DictationHistory {
    pub fn open(on_change: impl Fn() + Send + 'static) -> Self {
        let root = whisprgo_core::paths::history_dir();
        let entries = Arc::new(Mutex::new(load_manifest(&root)));
        let (jobs, receiver) = mpsc::channel::<Job>();
        let worker_entries = entries.clone();
        let worker_root = root.clone();
        std::thread::Builder::new()
            .name("whisprgo-history".into())
            .spawn(move || {
                lower_thread_priority();
                prune_orphans(&worker_root, &worker_entries.lock());
                for job in receiver {
                    let mut list = worker_entries.lock().clone();
                    match job {
                        Job::Add(new) => add(&worker_root, &mut list, new),
                        Job::Update {
                            id,
                            transcript,
                            model_id,
                            model_name,
                            latency,
                            error_message,
                        } => {
                            if let Some(entry) = list.iter_mut().find(|e| e.id == id) {
                                entry.transcript = transcript;
                                entry.model_id = model_id;
                                entry.model_name = model_name;
                                entry.latency = latency.map(|d| d.as_secs_f64());
                                entry.error_message = error_message;
                            }
                        }
                        Job::Remove(id) => {
                            if let Some(index) = list.iter().position(|e| e.id == id) {
                                let entry = list.remove(index);
                                let _ =
                                    std::fs::remove_file(worker_root.join(&entry.audio_file_name));
                            }
                        }
                        Job::Clear => {
                            for entry in list.drain(..) {
                                let _ =
                                    std::fs::remove_file(worker_root.join(&entry.audio_file_name));
                            }
                        }
                    }
                    save_manifest(&worker_root, &list);
                    *worker_entries.lock() = list;
                    on_change();
                }
            })
            .expect("history thread");
        Self {
            entries,
            jobs,
            root,
        }
    }

    pub fn entries(&self) -> Vec<HistoryEntry> {
        self.entries.lock().clone()
    }

    pub fn latest_transcript(&self) -> Option<String> {
        self.entries
            .lock()
            .iter()
            .find(|e| !e.transcript.is_empty())
            .map(|e| e.transcript.clone())
    }

    pub fn enqueue(&self, entry: NewEntry) {
        let _ = self.jobs.send(Job::Add(entry));
    }

    pub fn update_after_rerun(
        &self,
        id: Uuid,
        transcript: String,
        model_id: String,
        model_name: String,
        latency: Option<Duration>,
        error_message: Option<String>,
    ) {
        let _ = self.jobs.send(Job::Update {
            id,
            transcript,
            model_id,
            model_name,
            latency,
            error_message,
        });
    }

    pub fn remove(&self, id: Uuid) {
        let _ = self.jobs.send(Job::Remove(id));
    }

    pub fn clear(&self) {
        let _ = self.jobs.send(Job::Clear);
    }

    pub fn audio_path(&self, id: Uuid) -> Option<PathBuf> {
        let entries = self.entries.lock();
        let entry = entries.iter().find(|e| e.id == id)?;
        let path = self.root.join(&entry.audio_file_name);
        path.exists().then_some(path)
    }

    /// Decodes a saved recording (only on explicit replay or re-run).
    pub fn samples(&self, id: Uuid) -> anyhow::Result<Vec<f32>> {
        let path = self
            .audio_path(id)
            .ok_or_else(|| anyhow::anyhow!("The recording is no longer available."))?;
        whisprgo_audio::wav::read_file(&path)
    }
}

fn manifest_path(root: &std::path::Path) -> PathBuf {
    root.join("history.json")
}

fn load_manifest(root: &std::path::Path) -> Vec<HistoryEntry> {
    let Ok(bytes) = std::fs::read(manifest_path(root)) else {
        return Vec::new();
    };
    let mut entries: Vec<HistoryEntry> = serde_json::from_slice(&bytes).unwrap_or_default();
    entries.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    entries.truncate(MAXIMUM_ENTRY_COUNT);
    entries
}

fn save_manifest(root: &std::path::Path, entries: &[HistoryEntry]) {
    match serde_json::to_vec(entries) {
        Ok(json) => {
            if let Err(error) = whisprgo_core::paths::write_atomic(&manifest_path(root), &json) {
                log::warn!("Could not save history: {error}");
            }
        }
        Err(error) => log::warn!("Could not encode history: {error}"),
    }
}

fn add(root: &std::path::Path, list: &mut Vec<HistoryEntry>, new: NewEntry) {
    let id = Uuid::new_v4();
    let audio_file_name = format!("{id}.wav");
    if let Err(error) = whisprgo_audio::wav::write_file(
        &root.join(&audio_file_name),
        &new.samples,
        whisprgo_audio::SAMPLE_RATE,
    ) {
        log::warn!("Could not save dictation audio: {error}");
        return;
    }
    list.insert(
        0,
        HistoryEntry {
            id,
            created_at: Utc::now(),
            duration: new.duration.as_secs_f64(),
            audio_file_name,
            transcript: new.transcript,
            model_id: new.model_id,
            model_name: new.model_name,
            latency: new.latency.map(|d| d.as_secs_f64()),
            error_message: new.error_message,
        },
    );
    while list.len() > MAXIMUM_ENTRY_COUNT {
        if let Some(entry) = list.pop() {
            let _ = std::fs::remove_file(root.join(&entry.audio_file_name));
        }
    }
}

/// Removes WAV files the manifest no longer references (interrupted writes).
fn prune_orphans(root: &std::path::Path, entries: &[HistoryEntry]) {
    let Ok(dir) = std::fs::read_dir(root) else {
        return;
    };
    for item in dir.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        if name.ends_with(".wav") && !entries.iter().any(|e| e.audio_file_name == name) {
            let _ = std::fs::remove_file(item.path());
        }
        if name.contains(".tmp-") {
            let _ = std::fs::remove_file(item.path());
        }
    }
}

fn lower_thread_priority() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

/// "Today 14:03", "Yesterday 09:12", or "12 Dec 18:40".
pub fn date_label(date: &DateTime<Utc>) -> String {
    let local = date.with_timezone(&chrono::Local);
    let today = chrono::Local::now().date_naive();
    let day = local.date_naive();
    if day == today {
        format!("Today {}", local.format("%H:%M"))
    } else if Some(day) == today.pred_opt() {
        format!("Yesterday {}", local.format("%H:%M"))
    } else {
        local.format("%-d %b %H:%M").to_string()
    }
}

pub fn duration_label(seconds: f64) -> String {
    let total = seconds.round() as u64;
    if total < 60 {
        format!("{total}s")
    } else {
        format!("{}:{:02}", total / 60, total % 60)
    }
}
