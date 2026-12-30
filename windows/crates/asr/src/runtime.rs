//! The resident local model.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, anyhow};
use parking_lot::Mutex;
use tokio::sync::watch;
use whisprgo_core::TranscriptionModel;

use crate::engine::{self, LoadedModel};
use crate::planner::SAMPLE_RATE;
use crate::progress::ProgressRelay;
use crate::sources::{self, ModelSource};
use crate::store;

/// Typed failures callers may want to tell apart (`error.downcast_ref`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeError {
    #[error("{0} runs in the cloud; there is nothing to prepare on this device")]
    CloudModel(&'static str),
    #[error("{0} is not available on Windows")]
    Unsupported(&'static str),
    /// Preparing never downloads; the user asks for that separately.
    #[error("{0} is not downloaded")]
    NotDownloaded(&'static str),
    #[error("no on-device model is loaded")]
    NotReady,
    /// A newer `prepare` (or `release`) replaced this one. Not a failure to
    /// show the user.
    #[error("model preparation was superseded")]
    Superseded,
}

/// Cheap to clone; all clones share one resident model.
#[derive(Clone)]
pub struct TranscriptionRuntime {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    /// Mirrors `State::generation` so pending preparations stop as soon as
    /// they are superseded. Only sent while `state` is locked.
    generation: watch::Sender<u64>,
    /// Held by every inference and by model loading, so a model is only
    /// loaded once no inference still uses the previous one.
    gate: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct State {
    generation: u64,
    resident: Option<Arc<Resident>>,
    pending: Option<Pending>,
}

struct Resident {
    model: &'static TranscriptionModel,
    engine: LoadedModel,
}

/// The `prepare` currently loading a model. Further calls for
/// the same model join it instead of starting over.
struct Pending {
    model_id: &'static str,
    generation: u64,
    progress: watch::Receiver<f64>,
    outcome: watch::Receiver<Option<Outcome>>,
}

#[derive(Clone, Debug)]
enum Outcome {
    Ready,
    Superseded,
    Failed(String),
}

enum Begin {
    Ready,
    Join {
        progress: watch::Receiver<f64>,
        outcome: watch::Receiver<Option<Outcome>>,
    },
    Lead(Lead),
}

struct Lead {
    generation: u64,
    progress: watch::Sender<f64>,
    outcome: watch::Sender<Option<Outcome>>,
}

impl TranscriptionRuntime {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                generation: watch::Sender::new(0),
                gate: Arc::new(tokio::sync::Mutex::new(())),
            }),
        }
    }

    /// Makes `model` resident: loads it (reporting `1.0` once loading starts)
    /// and runs a short warm-up decode. Releases any other resident model
    /// first so two model graphs never coexist. Must run inside the shared
    /// Tokio runtime. Errors for cloud models, and with
    /// [`RuntimeError::NotDownloaded`] when files are missing: it never
    /// downloads. Call [`store::download`] when the user asks for that.
    ///
    /// Returns at once if `model` is already resident. A second call for a
    /// model that is still being prepared waits for the first (mirroring its
    /// progress). A call for another model, or `release`, supersedes a pending
    /// one, which then fails with [`RuntimeError::Superseded`].
    pub async fn prepare(
        &self,
        model: &'static TranscriptionModel,
        progress: impl Fn(f64) + Send + Sync + 'static,
    ) -> anyhow::Result<()> {
        if !model.is_local() {
            return Err(RuntimeError::CloudModel(model.name).into());
        }
        let source = sources::source_for(model).ok_or(RuntimeError::Unsupported(model.name))?;
        let relay = ProgressRelay::new(progress);
        loop {
            match self.inner.begin(model) {
                Begin::Ready => {
                    relay.send(1.0);
                    return Ok(());
                }
                Begin::Join { progress, outcome } => match join(progress, outcome, &relay).await {
                    Some(Outcome::Ready) => {
                        relay.send(1.0);
                        return Ok(());
                    }
                    Some(Outcome::Superseded) => return Err(RuntimeError::Superseded.into()),
                    Some(Outcome::Failed(message)) => return Err(anyhow!(message)),
                    // The leading call was dropped; take over.
                    None => continue,
                },
                Begin::Lead(lead) => return self.lead(model, source, lead, &relay).await,
            }
        }
    }

    /// Transcribes 16 kHz mono samples with the resident model (sanitized
    /// text). Inference is serialized across clones and runs on a blocking
    /// thread. Long audio is split at quiet points into windows the model
    /// handles well (Whisper: < 30 s). Errors if no model is resident.
    ///
    /// Waits while a model is being loaded.
    /// Dropping the future stops decoding after the current window.
    pub async fn transcribe(&self, samples: &[f32]) -> anyhow::Result<String> {
        let gate = self.inner.gate.clone().lock_owned().await;
        let resident = self
            .inner
            .state
            .lock()
            .resident
            .clone()
            .ok_or(RuntimeError::NotReady)?;
        if samples.is_empty() {
            return Ok(String::new());
        }
        let audio_seconds = samples.len() as f64 / SAMPLE_RATE as f64;
        let samples = samples.to_vec();
        let cancel = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(cancel.clone());
        let model_id = resident.model.id;
        let started = Instant::now();
        let text = whisprgo_core::rt::spawn_blocking(move || {
            let text = resident.engine.transcribe(&samples, &cancel);
            // The model may only be replaced once this inference let go of it.
            drop(resident);
            drop(gate);
            text
        })
        .await
        .context("the transcription task failed")?;
        let elapsed = started.elapsed();
        log::debug!(
            "{model_id} transcribed {audio_seconds:.1} s in {elapsed:?} (RTF {:.3})",
            elapsed.as_secs_f64() / audio_seconds
        );
        Ok(whisprgo_core::sanitizer::sanitize(&text))
    }

    /// ID of the resident model, if any.
    pub fn loaded_model_id(&self) -> Option<&'static str> {
        self.inner
            .state
            .lock()
            .resident
            .as_ref()
            .map(|resident| resident.model.id)
    }

    /// Drops the resident model and frees its memory. A transcription still
    /// running keeps it until it finishes; a pending `prepare` is superseded.
    pub fn release(&self) {
        let released = {
            let mut state = self.inner.state.lock();
            self.inner.bump(&mut state);
            state.pending = None;
            state.resident.take()
        };
        if let Some(resident) = released {
            log::info!("released {}", resident.model.id);
        }
    }

    async fn lead(
        &self,
        model: &'static TranscriptionModel,
        source: &'static ModelSource,
        lead: Lead,
        relay: &ProgressRelay<impl Fn(f64) + Send + Sync>,
    ) -> anyhow::Result<()> {
        let mut guard = LeadGuard {
            inner: self.inner.clone(),
            generation: lead.generation,
            outcome: Some(lead.outcome),
        };
        let publish = |value: f64| {
            lead.progress.send_replace(value);
            relay.send(value);
        };
        let result = self.load(model, source, lead.generation, &publish).await;
        guard.finish(match &result {
            Ok(()) => Outcome::Ready,
            Err(error)
                if error.downcast_ref::<RuntimeError>() == Some(&RuntimeError::Superseded) =>
            {
                Outcome::Superseded
            }
            Err(error) => Outcome::Failed(format!("{error:#}")),
        });
        result
    }

    async fn load(
        &self,
        model: &'static TranscriptionModel,
        source: &'static ModelSource,
        generation: u64,
        publish: &(dyn Fn(f64) + Send + Sync),
    ) -> anyhow::Result<()> {
        let superseded = || superseded(self.inner.generation.subscribe(), generation);

        if !store::is_downloaded(model) {
            return Err(RuntimeError::NotDownloaded(model.name).into());
        }
        publish(1.0);

        // Wait for any inference still using the previous model.
        let gate = tokio::select! {
            biased;
            () = superseded() => return Err(RuntimeError::Superseded.into()),
            gate = self.inner.gate.clone().lock_owned() => gate,
        };
        if self.inner.state.lock().generation != generation {
            return Err(RuntimeError::Superseded.into());
        }

        let dir = store::model_dir(model);
        let threads = engine::inference_threads();
        let (loaded, gate) = whisprgo_core::rt::spawn_blocking(move || {
            (LoadedModel::load_and_warm_up(source, &dir, threads), gate)
        })
        .await
        .context("the model loading task failed")?;
        let (engine, timings) = loaded?;
        log::info!(
            "loaded {} with {threads} threads in {:?}, warmed up in {:?}",
            model.id,
            timings.load,
            timings.warm_up
        );

        let mut state = self.inner.state.lock();
        if state.generation != generation {
            drop(state);
            drop(engine);
            return Err(RuntimeError::Superseded.into());
        }
        state.resident = Some(Arc::new(Resident { model, engine }));
        state.pending = None;
        drop(state);
        drop(gate);
        Ok(())
    }
}

impl Default for TranscriptionRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl Inner {
    fn bump(&self, state: &mut State) -> u64 {
        state.generation += 1;
        self.generation.send_replace(state.generation);
        state.generation
    }

    fn begin(&self, model: &'static TranscriptionModel) -> Begin {
        let released;
        let begin = {
            let mut state = self.state.lock();
            if state.pending.is_none()
                && state
                    .resident
                    .as_ref()
                    .is_some_and(|r| r.model.id == model.id)
            {
                return Begin::Ready;
            }
            if let Some(pending) = &state.pending
                && pending.model_id == model.id
            {
                return Begin::Join {
                    progress: pending.progress.clone(),
                    outcome: pending.outcome.clone(),
                };
            }
            let generation = self.bump(&mut state);
            released = state.resident.take();
            let (progress, progress_rx) = watch::channel(0.0);
            let (outcome, outcome_rx) = watch::channel(None);
            state.pending = Some(Pending {
                model_id: model.id,
                generation,
                progress: progress_rx,
                outcome: outcome_rx,
            });
            Begin::Lead(Lead {
                generation,
                progress,
                outcome,
            })
        };
        if let Some(resident) = released {
            log::info!("released {} to prepare {}", resident.model.id, model.id);
        }
        begin
    }
}

/// Clears the pending record when the leading `prepare` ends, however it
/// ends. If it is dropped mid-way, joiners see the outcome channel close and
/// one of them takes over.
struct LeadGuard {
    inner: Arc<Inner>,
    generation: u64,
    outcome: Option<watch::Sender<Option<Outcome>>>,
}

impl LeadGuard {
    fn finish(&mut self, outcome: Outcome) {
        self.clear_pending();
        if let Some(sender) = self.outcome.take() {
            sender.send_replace(Some(outcome));
        }
    }

    fn clear_pending(&self) {
        let mut state = self.inner.state.lock();
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.generation == self.generation)
        {
            state.pending = None;
        }
    }
}

impl Drop for LeadGuard {
    fn drop(&mut self) {
        if self.outcome.is_some() {
            self.clear_pending();
        }
    }
}

/// Mirrors a leading `prepare`'s progress until it ends. `None` if it was
/// dropped without an outcome.
async fn join(
    mut progress: watch::Receiver<f64>,
    mut outcome: watch::Receiver<Option<Outcome>>,
    relay: &ProgressRelay<impl Fn(f64) + Send + Sync>,
) -> Option<Outcome> {
    relay.send(*progress.borrow_and_update());
    loop {
        if let Some(result) = outcome.borrow_and_update().clone() {
            return Some(result);
        }
        tokio::select! {
            changed = outcome.changed() => {
                if changed.is_err() {
                    return outcome.borrow().clone();
                }
            }
            Ok(()) = progress.changed() => relay.send(*progress.borrow_and_update()),
        }
    }
}

async fn superseded(mut generation: watch::Receiver<u64>, mine: u64) {
    let _ = generation.wait_for(|current| *current != mine).await;
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use whisprgo_core::ModelCatalog;

    use super::*;

    #[test]
    fn cloud_models_are_rejected() {
        let runtime = TranscriptionRuntime::new();
        let cloud = ModelCatalog::ALL.iter().find(|m| !m.is_local()).unwrap();
        let error = whisprgo_core::rt::block_on(runtime.prepare(cloud, |_| {})).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RuntimeError>(),
            Some(RuntimeError::CloudModel(_))
        ));
        assert_eq!(runtime.loaded_model_id(), None);
    }

    #[test]
    fn missing_models_are_not_downloaded() {
        let runtime = TranscriptionRuntime::new();
        for model in ModelCatalog::local().filter(|m| !store::is_downloaded(m)) {
            let error = whisprgo_core::rt::block_on(runtime.prepare(model, |_| {})).unwrap_err();
            assert_eq!(
                error.downcast_ref::<RuntimeError>(),
                Some(&RuntimeError::NotDownloaded(model.name))
            );
            assert!(!store::model_dir(model).exists());
        }
    }

    #[test]
    fn transcribing_without_a_model_errors() {
        let runtime = TranscriptionRuntime::new();
        let error = whisprgo_core::rt::block_on(runtime.transcribe(&[0.0; 1_600])).unwrap_err();
        assert_eq!(
            error.downcast_ref::<RuntimeError>(),
            Some(&RuntimeError::NotReady)
        );
        runtime.release();
        assert_eq!(runtime.loaded_model_id(), None);
    }

    #[test]
    fn a_new_request_supersedes_and_joins() {
        let runtime = TranscriptionRuntime::new();
        let models: Vec<_> = ModelCatalog::local().collect();
        let (a, b) = (models[0], models[1]);

        let Begin::Lead(lead_a) = runtime.inner.begin(a) else {
            panic!("expected to lead")
        };
        // Same model: join.
        assert!(matches!(runtime.inner.begin(a), Begin::Join { .. }));
        // Another model: supersedes A and leads.
        let mut watch_a = runtime.inner.generation.subscribe();
        let Begin::Lead(lead_b) = runtime.inner.begin(b) else {
            panic!("expected to lead")
        };
        assert!(lead_b.generation > lead_a.generation);
        assert_ne!(*watch_a.borrow_and_update(), lead_a.generation);

        // release() supersedes B and clears the pending record.
        runtime.release();
        assert!(runtime.inner.state.lock().pending.is_none());
        assert!(matches!(runtime.inner.begin(b), Begin::Lead(_)));
    }

    #[test]
    fn joiners_follow_the_leader() {
        whisprgo_core::rt::block_on(async {
            let (progress_tx, progress_rx) = watch::channel(0.0);
            let (outcome_tx, outcome_rx) = watch::channel(None);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = seen.clone();
            let relay = ProgressRelay::new(move |v| sink.lock().push(v));
            let joiner = async { join(progress_rx, outcome_rx, &relay).await };
            let leader = async {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                progress_tx.send_replace(0.5);
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                outcome_tx.send_replace(Some(Outcome::Ready));
            };
            let (outcome, ()) = tokio::join!(joiner, leader);
            assert!(matches!(outcome, Some(Outcome::Ready)));
            assert_eq!(*seen.lock(), vec![0.0, 0.5]);

            // A dropped leader yields None, so the joiner takes over.
            let (_progress_tx, progress_rx) = watch::channel(0.0);
            let (outcome_tx, outcome_rx) = watch::channel(None);
            drop(outcome_tx);
            assert!(join(progress_rx, outcome_rx, &relay).await.is_none());
        });
    }
}
