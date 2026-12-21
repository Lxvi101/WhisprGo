//! Where each on-device model comes from.
//!
//! Every model is downloaded file by file from the Hugging Face repository
//! that sherpa-onnx's author publishes for it, pinned to an exact commit.
//! Sizes and SHA-256 digests come from that commit's tree (Git LFS pointers
//! for the ONNX graphs; hashed once by hand for the small `tokens.txt` files,
//! whose Git blob IDs were checked as well). Only the int8 graphs are fetched.

use whisprgo_core::{TranscriptionBackend, TranscriptionModel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemoteFile {
    /// Path inside the repository; also the file name on disk.
    pub path: &'static str,
    pub size: u64,
    /// Lowercase hex SHA-256 of the file contents.
    pub sha256: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// NeMo TDT transducer (Parakeet).
    NemoTransducer {
        encoder: &'static str,
        decoder: &'static str,
        joiner: &'static str,
        tokens: &'static str,
    },
    Whisper {
        encoder: &'static str,
        decoder: &'static str,
        tokens: &'static str,
        /// Multilingual checkpoints detect the language per window;
        /// `.en` checkpoints are English only.
        multilingual: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModelSource {
    pub repo: &'static str,
    pub revision: &'static str,
    pub layout: Layout,
    pub files: &'static [RemoteFile],
}

impl ModelSource {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

pub(crate) const PARAKEET_V3: ModelSource = ModelSource {
    repo: "csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8",
    revision: "47ae16ffe8296c615b38407145d645adf5f9e8c0",
    layout: Layout::NemoTransducer {
        encoder: "encoder.int8.onnx",
        decoder: "decoder.int8.onnx",
        joiner: "joiner.int8.onnx",
        tokens: "tokens.txt",
    },
    files: &[
        RemoteFile {
            path: "encoder.int8.onnx",
            size: 653_312_901,
            sha256: "269c3819b33395c9a85b68afa6378d76cb52ccb2f38cb9e657285c23e0a1ebe8",
        },
        RemoteFile {
            path: "decoder.int8.onnx",
            size: 11_845_274,
            sha256: "0222a86147299d4dee90edf95b6d13827edb42ad8b7c9cf0b2582f030937c0b5",
        },
        RemoteFile {
            path: "joiner.int8.onnx",
            size: 6_355_277,
            sha256: "cbd02f3696e9944970111fb439d9c3fd365a80374565f13f2b9c7007d253fc98",
        },
        RemoteFile {
            path: "tokens.txt",
            size: 93_939,
            sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
        },
    ],
};

/// `tokens.txt` shared by the English-only Whisper checkpoints.
const WHISPER_EN_TOKENS: (u64, &str) = (
    835_554,
    "306cd27f03c1a714eca7108e03d66b7dc042abe8c258b44c199a7ed9838dd930",
);
/// `tokens.txt` shared by the multilingual Whisper checkpoints.
const WHISPER_MULTI_TOKENS: (u64, &str) = (
    816_730,
    "b34b360dbb493e781e479794586d661700670d65564001f23024971d1f2fa126",
);

pub(crate) const WHISPER_TINY_EN: ModelSource = ModelSource {
    repo: "csukuangfj/sherpa-onnx-whisper-tiny.en",
    revision: "d026532c022fa99fd789d6b32446a1df7b6bfc43",
    layout: Layout::Whisper {
        encoder: "tiny.en-encoder.int8.onnx",
        decoder: "tiny.en-decoder.int8.onnx",
        tokens: "tiny.en-tokens.txt",
        multilingual: false,
    },
    files: &[
        RemoteFile {
            path: "tiny.en-encoder.int8.onnx",
            size: 12_937_772,
            sha256: "0ce578b827c94a961aacb8fa14b02f096504b337e5c94be37c36238cbe3e8bc6",
        },
        RemoteFile {
            path: "tiny.en-decoder.int8.onnx",
            size: 89_853_865,
            sha256: "06c0e6ff6348d427e51839219d1c886c18cfdf411e629e33f5e1679bff9c1527",
        },
        RemoteFile {
            path: "tiny.en-tokens.txt",
            size: WHISPER_EN_TOKENS.0,
            sha256: WHISPER_EN_TOKENS.1,
        },
    ],
};

pub(crate) const WHISPER_BASE_EN: ModelSource = ModelSource {
    repo: "csukuangfj/sherpa-onnx-whisper-base.en",
    revision: "59eea950fc76df2453efb57e6c0fd334548e8ffe",
    layout: Layout::Whisper {
        encoder: "base.en-encoder.int8.onnx",
        decoder: "base.en-decoder.int8.onnx",
        tokens: "base.en-tokens.txt",
        multilingual: false,
    },
    files: &[
        RemoteFile {
            path: "base.en-encoder.int8.onnx",
            size: 29_120_534,
            sha256: "ef6b936f4c9b1d90a3b68634b60c4ed8576b26172b33c2535ec0e933c9edb823",
        },
        RemoteFile {
            path: "base.en-decoder.int8.onnx",
            size: 130_669_978,
            sha256: "f7162ad6db2dbef16cfaeaa7f945b9d7dd9c1b8d472f6aca82f2273d185e4d41",
        },
        RemoteFile {
            path: "base.en-tokens.txt",
            size: WHISPER_EN_TOKENS.0,
            sha256: WHISPER_EN_TOKENS.1,
        },
    ],
};

pub(crate) const WHISPER_SMALL: ModelSource = ModelSource {
    repo: "csukuangfj/sherpa-onnx-whisper-small",
    revision: "8f3c18b358db4d1f2fc1eae49d75cd20989e4309",
    layout: Layout::Whisper {
        encoder: "small-encoder.int8.onnx",
        decoder: "small-decoder.int8.onnx",
        tokens: "small-tokens.txt",
        multilingual: true,
    },
    files: &[
        RemoteFile {
            path: "small-encoder.int8.onnx",
            size: 112_442_483,
            sha256: "4cbe7b22fa9026b843b60a68640c747de05bafb1a11b57edc0e66c232d9f33a9",
        },
        RemoteFile {
            path: "small-decoder.int8.onnx",
            size: 262_226_114,
            sha256: "acad50b5c782696e91b55914cc5ab4f756f1532f76e22aa6fc615f39fb69a8ee",
        },
        RemoteFile {
            path: "small-tokens.txt",
            size: WHISPER_MULTI_TOKENS.0,
            sha256: WHISPER_MULTI_TOKENS.1,
        },
    ],
};

/// Whisper large-v3-turbo.
pub(crate) const WHISPER_TURBO: ModelSource = ModelSource {
    repo: "csukuangfj/sherpa-onnx-whisper-turbo",
    revision: "2ca6ff69fc878651b770880507669577ac41c2ff",
    layout: Layout::Whisper {
        encoder: "turbo-encoder.int8.onnx",
        decoder: "turbo-decoder.int8.onnx",
        tokens: "turbo-tokens.txt",
        multilingual: true,
    },
    files: &[
        RemoteFile {
            path: "turbo-encoder.int8.onnx",
            size: 674_716_297,
            sha256: "b02dcdf54f348741e93fe732b67d933c8dcb6735655f710640143081db38878b",
        },
        RemoteFile {
            path: "turbo-decoder.int8.onnx",
            size: 361_080_764,
            sha256: "20accd02388482eb3a46bd615631adfdc85e1eb2c7db9ea3f02a40ffe6b81547",
        },
        RemoteFile {
            path: "turbo-tokens.txt",
            size: WHISPER_MULTI_TOKENS.0,
            sha256: WHISPER_MULTI_TOKENS.1,
        },
    ],
};

/// The pinned source for a local model; `None` for cloud models and unknown
/// Whisper variants.
pub(crate) fn source_for(model: &TranscriptionModel) -> Option<&'static ModelSource> {
    match model.backend {
        TranscriptionBackend::LocalParakeet { .. } => Some(&PARAKEET_V3),
        TranscriptionBackend::LocalWhisper { variant, .. } => match variant {
            "tiny.en" => Some(&WHISPER_TINY_EN),
            "base.en" => Some(&WHISPER_BASE_EN),
            "small" => Some(&WHISPER_SMALL),
            "turbo" | "large-v3-turbo" => Some(&WHISPER_TURBO),
            _ => None,
        },
        TranscriptionBackend::OpenAi { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use whisprgo_core::ModelCatalog;

    #[test]
    fn every_local_catalog_model_has_a_source() {
        for model in ModelCatalog::local() {
            assert!(source_for(model).is_some(), "{} has no source", model.id);
        }
        for model in ModelCatalog::ALL.iter().filter(|m| !m.is_local()) {
            assert!(source_for(model).is_none());
        }
    }

    #[test]
    fn sources_are_well_formed() {
        for source in [
            &PARAKEET_V3,
            &WHISPER_TINY_EN,
            &WHISPER_BASE_EN,
            &WHISPER_SMALL,
            &WHISPER_TURBO,
        ] {
            assert_eq!(source.revision.len(), 40);
            for file in source.files {
                assert_eq!(file.sha256.len(), 64, "{}", file.path);
                assert!(
                    file.sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                );
                assert!(!file.path.contains(['/', '\\']) && !file.path.starts_with('.'));
                assert!(file.size > 0);
            }
            let named: Vec<&str> = match source.layout {
                Layout::NemoTransducer {
                    encoder,
                    decoder,
                    joiner,
                    tokens,
                } => {
                    vec![encoder, decoder, joiner, tokens]
                }
                Layout::Whisper {
                    encoder,
                    decoder,
                    tokens,
                    ..
                } => vec![encoder, decoder, tokens],
            };
            for name in named {
                assert!(
                    source.files.iter().any(|f| f.path == name),
                    "{name} not downloaded"
                );
            }
        }
    }
}
