//! The transcription models WhisprGo offers on Windows.
//!
//! On-device models run through sherpa-onnx (ONNX Runtime, CPU). Phonon 2.5
//! depends on MLX/Metal on the Mac and is not offered here yet; Parakeet TDT
//! 0.6B v3, the network Phonon retrains, is the Windows default instead.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TranscriptionBackend {
    /// NVIDIA Parakeet TDT 0.6B v3 (int8 ONNX transducer), 25 European languages.
    LocalParakeet { size_mb: u32 },
    /// OpenAI Whisper exported to ONNX by sherpa-onnx. `variant` is the
    /// sherpa-onnx model name, such as `tiny.en`, `base.en`, `small`, `turbo`.
    LocalWhisper { variant: &'static str, size_mb: u32 },
    /// OpenAI `/v1/audio/transcriptions`.
    OpenAi { model: &'static str },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModelTier {
    /// The current on-device generation, shown first.
    Featured,
    /// Older on-device engines, still supported for existing setups.
    Legacy,
    Cloud,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Highlights {
    pub language_count: u32,
    /// Average word error rate on the Open ASR Leaderboard's English test sets, in percent.
    pub english_word_error_rate: f32,
    pub tagline: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TranscriptionModel {
    pub id: &'static str,
    pub name: &'static str,
    pub detail: &'static str,
    pub backend: TranscriptionBackend,
    pub languages: &'static str,
    pub speed: &'static str,
    pub tier: ModelTier,
    pub highlights: Option<Highlights>,
}

impl TranscriptionModel {
    pub fn is_local(&self) -> bool {
        !matches!(self.backend, TranscriptionBackend::OpenAi { .. })
    }

    pub fn provider_name(&self) -> &'static str {
        if self.is_local() {
            "On device"
        } else {
            "OpenAI"
        }
    }

    pub fn size_mb(&self) -> Option<u32> {
        match self.backend {
            TranscriptionBackend::LocalParakeet { size_mb }
            | TranscriptionBackend::LocalWhisper { size_mb, .. } => Some(size_mb),
            TranscriptionBackend::OpenAi { .. } => None,
        }
    }

    pub fn size_label(&self) -> Option<String> {
        self.size_mb().map(|mb| {
            if mb >= 1_000 {
                format!("{:.1} GB", mb as f64 / 1_000.0)
            } else {
                format!("{mb} MB")
            }
        })
    }

    /// Whether Instruct Pro may prepare cleanup drafts while recording with this model.
    pub fn supports_pro_drafts(&self) -> bool {
        matches!(self.backend, TranscriptionBackend::LocalParakeet { .. })
    }
}

pub struct ModelCatalog;

impl ModelCatalog {
    pub const DEFAULT_MODEL_ID: &'static str = "local.parakeet.v3";

    pub const ALL: &'static [TranscriptionModel] = &[
        TranscriptionModel {
            id: "local.parakeet.v3",
            name: "Parakeet TDT 0.6B v3",
            detail: "Accurate dictation in 25 languages, on device",
            backend: TranscriptionBackend::LocalParakeet { size_mb: 670 },
            languages: "25 European languages",
            speed: "Very fast",
            tier: ModelTier::Featured,
            highlights: Some(Highlights {
                language_count: 25,
                english_word_error_rate: 6.34,
                tagline: "Best all-rounder",
            }),
        },
        TranscriptionModel {
            id: "local.tiny.en",
            name: "Whisper Tiny English",
            detail: "Smallest footprint and fastest response",
            backend: TranscriptionBackend::LocalWhisper {
                variant: "tiny.en",
                size_mb: 100,
            },
            languages: "English",
            speed: "Fastest",
            tier: ModelTier::Legacy,
            highlights: None,
        },
        TranscriptionModel {
            id: "local.base.en",
            name: "Whisper Base English",
            detail: "The best everyday speed and memory balance",
            backend: TranscriptionBackend::LocalWhisper {
                variant: "base.en",
                size_mb: 160,
            },
            languages: "English",
            speed: "Very fast",
            tier: ModelTier::Legacy,
            highlights: None,
        },
        TranscriptionModel {
            id: "local.small",
            name: "Whisper Small",
            detail: "More accurate multilingual dictation",
            backend: TranscriptionBackend::LocalWhisper {
                variant: "small",
                size_mb: 360,
            },
            languages: "Multilingual",
            speed: "Fast",
            tier: ModelTier::Legacy,
            highlights: None,
        },
        TranscriptionModel {
            id: "local.large.turbo",
            name: "Whisper Large v3 Turbo",
            detail: "Highest Whisper accuracy with a larger memory cost",
            backend: TranscriptionBackend::LocalWhisper {
                variant: "turbo",
                size_mb: 1_000,
            },
            languages: "Multilingual",
            speed: "Balanced",
            tier: ModelTier::Legacy,
            highlights: None,
        },
        TranscriptionModel {
            id: "openai.gpt-transcribe",
            name: "GPT Transcribe",
            detail: "OpenAI's recommended file transcription model",
            backend: TranscriptionBackend::OpenAi {
                model: "gpt-transcribe",
            },
            languages: "Multilingual",
            speed: "Cloud",
            tier: ModelTier::Cloud,
            highlights: None,
        },
        TranscriptionModel {
            id: "openai.gpt-4o-mini-transcribe",
            name: "GPT-4o Mini Transcribe",
            detail: "A compact API-backed transcription option",
            backend: TranscriptionBackend::OpenAi {
                model: "gpt-4o-mini-transcribe",
            },
            languages: "Multilingual",
            speed: "Cloud",
            tier: ModelTier::Cloud,
            highlights: None,
        },
        TranscriptionModel {
            id: "openai.whisper-1",
            name: "Whisper API",
            detail: "Compatibility model for existing OpenAI accounts",
            backend: TranscriptionBackend::OpenAi { model: "whisper-1" },
            languages: "Multilingual",
            speed: "Cloud",
            tier: ModelTier::Cloud,
            highlights: None,
        },
    ];

    /// Looks up a model, falling back to the default for unknown or retired IDs
    /// (for example a Mac-only Phonon ID in imported settings).
    pub fn model(id: &str) -> &'static TranscriptionModel {
        Self::ALL
            .iter()
            .find(|model| model.id == id)
            .or_else(|| {
                Self::ALL
                    .iter()
                    .find(|model| model.id == Self::DEFAULT_MODEL_ID)
            })
            .unwrap_or(&Self::ALL[0])
    }

    pub fn exact(id: &str) -> Option<&'static TranscriptionModel> {
        Self::ALL.iter().find(|model| model.id == id)
    }

    pub fn tier(tier: ModelTier) -> impl Iterator<Item = &'static TranscriptionModel> {
        Self::ALL.iter().filter(move |model| model.tier == tier)
    }

    pub fn local() -> impl Iterator<Item = &'static TranscriptionModel> {
        Self::ALL.iter().filter(|model| model.is_local())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_ids_fall_back_to_default() {
        assert_eq!(
            ModelCatalog::model("local.phonon.2.5").id,
            ModelCatalog::DEFAULT_MODEL_ID
        );
    }

    #[test]
    fn ids_are_unique() {
        let mut ids: Vec<_> = ModelCatalog::ALL.iter().map(|m| m.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), ModelCatalog::ALL.len());
    }
}
