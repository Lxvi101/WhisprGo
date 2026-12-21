//! A loaded sherpa-onnx offline recognizer.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use sherpa_onnx::{
    OfflineModelConfig, OfflineRecognizer, OfflineRecognizerConfig, OfflineTransducerModelConfig,
    OfflineWhisperModelConfig,
};

use crate::planner::{self, SAMPLE_RATE, WindowPolicy};
use crate::sources::{Layout, ModelSource};

pub(crate) struct LoadedModel {
    recognizer: OfflineRecognizer,
    policy: &'static WindowPolicy,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct LoadTimings {
    pub load: Duration,
    pub warm_up: Duration,
}

/// Intra-op threads for ONNX Runtime. Physical cores give the lowest latency;
/// SMT siblings add contention, and more than eight threads stop paying off
/// for one stream.
pub(crate) fn inference_threads() -> usize {
    if let Ok(value) = std::env::var("WHISPRGO_ASR_THREADS")
        && let Ok(threads) = value.trim().parse::<usize>()
        && threads > 0
    {
        return threads.min(64);
    }
    crate::cpu::physical_cores().clamp(1, 8)
}

impl LoadedModel {
    /// Loads the model's graphs from `dir`. Blocking; takes seconds.
    pub fn load(source: &ModelSource, dir: &Path, threads: usize) -> anyhow::Result<Self> {
        let path = |name: &str| -> anyhow::Result<Option<String>> {
            let path = dir.join(name);
            if !path.is_file() {
                bail!("model file {} is missing", path.display());
            }
            Ok(Some(crate::cpu::loader_path(&path)?))
        };

        let mut model_config = OfflineModelConfig {
            num_threads: threads as i32,
            provider: Some("cpu".into()),
            debug: false,
            ..Default::default()
        };
        let policy = match source.layout {
            Layout::NemoTransducer {
                encoder,
                decoder,
                joiner,
                tokens,
            } => {
                model_config.transducer = OfflineTransducerModelConfig {
                    encoder: path(encoder)?,
                    decoder: path(decoder)?,
                    joiner: path(joiner)?,
                };
                model_config.tokens = path(tokens)?;
                model_config.model_type = Some("nemo_transducer".into());
                &planner::PARAKEET
            }
            Layout::Whisper {
                encoder,
                decoder,
                tokens,
                multilingual,
            } => {
                model_config.whisper = OfflineWhisperModelConfig {
                    encoder: path(encoder)?,
                    decoder: path(decoder)?,
                    // Empty: detect the language of every window.
                    language: Some(if multilingual {
                        String::new()
                    } else {
                        "en".into()
                    }),
                    task: Some("transcribe".into()),
                    // -1 keeps sherpa-onnx's default tail padding.
                    tail_paddings: -1,
                    enable_token_timestamps: false,
                    enable_segment_timestamps: false,
                };
                model_config.tokens = path(tokens)?;
                model_config.model_type = Some("whisper".into());
                &planner::WHISPER
            }
        };

        let config = OfflineRecognizerConfig {
            model_config,
            decoding_method: Some("greedy_search".into()),
            ..Default::default()
        };
        let recognizer = OfflineRecognizer::create(&config).with_context(|| {
            format!(
                "sherpa-onnx could not load the model in {}; remove it and download it again",
                dir.display()
            )
        })?;
        Ok(Self { recognizer, policy })
    }

    /// Loads and runs one short decode so ONNX Runtime allocates its arenas
    /// and picks kernels before the first dictation rather than during it.
    pub fn load_and_warm_up(
        source: &ModelSource,
        dir: &Path,
        threads: usize,
    ) -> anyhow::Result<(Self, LoadTimings)> {
        let started = Instant::now();
        let model = Self::load(source, dir, threads)?;
        let load = started.elapsed();
        let started = Instant::now();
        model.warm_up();
        Ok((
            model,
            LoadTimings {
                load,
                warm_up: started.elapsed(),
            },
        ))
    }

    pub fn warm_up(&self) {
        // One second of quiet, deterministic noise.
        let mut seed = 0x2545_f491u32;
        let noise: Vec<f32> = (0..SAMPLE_RATE)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed as f32 / u32::MAX as f32 - 0.5) * 0.002
            })
            .collect();
        let _ = self.decode_window(&noise);
    }

    /// Transcribes a whole recording: silence is skipped, quiet input is
    /// lifted, long input is decoded window by window. Returns raw
    /// (unsanitized) text. Stops early once `cancel` is set.
    pub fn transcribe(&self, samples: &[f32], cancel: &AtomicBool) -> String {
        if planner::is_silent(samples) {
            return String::new();
        }
        let gain = planner::normalizing_gain(samples);
        let mut texts = Vec::new();
        let mut buffer = Vec::new();
        let plan = planner::plan(samples, self.policy);
        for window in plan {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let window = &samples[window];
            if planner::is_silent(window) {
                continue;
            }
            buffer.clear();
            buffer.extend(window.iter().map(|s| (s * gain).clamp(-1.0, 1.0)));
            let text = self.decode_window(&buffer);
            let text = text.trim();
            if !text.is_empty() {
                texts.push(text.to_owned());
            }
        }
        texts.join(" ")
    }

    fn decode_window(&self, samples: &[f32]) -> String {
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(SAMPLE_RATE as i32, samples);
        self.recognizer.decode(&stream);
        stream
            .get_result()
            .map(|result| result.text)
            .unwrap_or_default()
    }
}
