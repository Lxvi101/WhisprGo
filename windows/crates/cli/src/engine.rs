//! The dictation modes, applied to sections of a file instead of a live
//! recording. Each section goes through the path a dictation of the same
//! audio would take, minus nearby-text context (a file has no text field).

use anyhow::anyhow;
use whisprgo_asr::TranscriptionRuntime;
use whisprgo_cloud::{
    ChatGptAuth, ChatGptTranscriber, CloudError, GeminiTranscriber, InstructProClient,
    OpenAiTranscriber, gemini_vocabulary,
};
use whisprgo_core::{
    DictationMode, ProModeEngine, ProProfile, TranscriptionBackend, TranscriptionModel,
};

pub struct Configuration {
    pub mode: DictationMode,
    pub pro_engine: ProModeEngine,
    pub model: &'static TranscriptionModel,
    pub profile: ProProfile,
    /// Set by `--download`. Without it a missing model is an error.
    pub download_model: bool,
}

pub struct SectionResult {
    pub text: String,
    pub warning: Option<String>,
}

enum Backend {
    Unprepared,
    ChatGpt(ChatGptTranscriber),
    Local(TranscriptionRuntime),
    OpenAi(OpenAiTranscriber, &'static str),
    Instruct {
        transcriber: Box<Backend>,
        cleanup: InstructProClient,
    },
    Gemini(GeminiTranscriber),
}

pub struct FileEngine {
    pub configuration: Configuration,
    backend: Backend,
}

impl FileEngine {
    pub fn new(configuration: Configuration) -> Self {
        Self {
            configuration,
            backend: Backend::Unprepared,
        }
    }

    /// A short label such as "ChatGPT" or "Pro · Instruct (Parakeet + …)".
    pub fn summary(&self) -> String {
        let c = &self.configuration;
        match c.mode {
            DictationMode::ChatGpt => format!("ChatGPT ({})", ChatGptTranscriber::DISPLAY_NAME),
            DictationMode::Fast => format!("Fast · {}", c.model.name),
            DictationMode::Pro => match c.pro_engine {
                ProModeEngine::Instruct => format!(
                    "Pro · Instruct ({} + {}) · profile {}",
                    c.model.name,
                    whisprgo_cloud::instruct::MODEL,
                    c.profile.name
                ),
                ProModeEngine::GeminiTranscribe => {
                    format!(
                        "Pro · {} · profile {}",
                        c.pro_engine.title(),
                        c.profile.name
                    )
                }
            },
        }
    }

    /// Sections sent concurrently when the caller does not choose.
    pub fn default_jobs(&self) -> usize {
        match self.configuration.mode {
            DictationMode::ChatGpt => 4,
            DictationMode::Fast => {
                if self.configuration.model.is_local() {
                    1
                } else {
                    4
                }
            }
            DictationMode::Pro => 3,
        }
    }

    /// Checks credentials and loads any local model before the first file, so
    /// a missing sign-in fails once instead of on every section.
    pub async fn prepare(
        &mut self,
        progress: impl Fn(String) + Send + Sync + 'static,
    ) -> anyhow::Result<()> {
        let c = &self.configuration;
        self.backend = match c.mode {
            DictationMode::ChatGpt => {
                let auth = ChatGptAuth::new();
                if auth.account().is_none() {
                    return Err(CloudError::SignInRequired.into());
                }
                auth.renew_if_needed_soon().await;
                Backend::ChatGpt(ChatGptTranscriber::new(auth))
            }
            DictationMode::Fast => transcriber(c.model, c.download_model, progress).await?,
            DictationMode::Pro => match c.pro_engine {
                ProModeEngine::Instruct => {
                    let cleanup = InstructProClient::new()?;
                    Backend::Instruct {
                        transcriber: Box::new(transcriber(c.model, c.download_model, progress).await?),
                        cleanup,
                    }
                }
                ProModeEngine::GeminiTranscribe => Backend::Gemini(GeminiTranscriber::new()?),
            },
        };
        Ok(())
    }

    pub async fn transcribe(&self, samples: &[f32]) -> anyhow::Result<SectionResult> {
        let plain = |text: String| SectionResult {
            text,
            warning: None,
        };
        match &self.backend {
            Backend::Instruct {
                transcriber,
                cleanup,
            } => {
                let raw = transcribe_with(transcriber, samples).await?;
                match cleanup
                    .polish(&raw, None, &self.configuration.profile.prompt)
                    .await
                {
                    Ok(polished) => Ok(plain(polished)),
                    Err(CloudError::Cancelled) => Err(CloudError::Cancelled.into()),
                    Err(error) => Ok(SectionResult {
                        text: raw,
                        warning: Some(format!(
                            "Instruct cleanup failed, kept the Fast transcript: {error}"
                        )),
                    }),
                }
            }
            Backend::Gemini(gemini) => {
                let vocabulary = gemini_vocabulary(&self.configuration.profile.prompt, None);
                Ok(plain(gemini.transcribe(samples, &vocabulary).await?))
            }
            other => Ok(plain(transcribe_with(other, samples).await?)),
        }
    }
}

async fn transcriber(
    model: &'static TranscriptionModel,
    download: bool,
    progress: impl Fn(String) + Send + Sync + 'static,
) -> anyhow::Result<Backend> {
    match model.backend {
        TranscriptionBackend::OpenAi { model: id } => {
            if whisprgo_core::secrets::openai_api_key().is_none() {
                return Err(CloudError::MissingApiKey("OpenAI").into());
            }
            Ok(Backend::OpenAi(OpenAiTranscriber::new(), id))
        }
        _ => {
            let runtime = TranscriptionRuntime::new();
            let name = model.name;
            progress(format!("Loading {name}…"));
            if !whisprgo_asr::store::is_downloaded(model) {
                if !download {
                    let size = model.size_label().unwrap_or_default();
                    anyhow::bail!(
                        "{name} is not downloaded. Add --download to download it ({size}), or download it in WhisprGo Settings > Models."
                    );
                }
                whisprgo_asr::store::download(model, move |fraction| {
                    if fraction < 1.0 {
                        progress(format!("Downloading {name}… {:.0}%", fraction * 100.0));
                    }
                })
                .await?;
            }
            runtime.prepare(model, |_| {}).await?;
            Ok(Backend::Local(runtime))
        }
    }
}

async fn transcribe_with(backend: &Backend, samples: &[f32]) -> anyhow::Result<String> {
    match backend {
        Backend::ChatGpt(client) => Ok(client.transcribe(samples).await?),
        Backend::Local(runtime) => runtime.transcribe(samples).await,
        Backend::OpenAi(client, model) => Ok(client.transcribe(samples, model).await?),
        Backend::Gemini(client) => Ok(client.transcribe(samples, &[]).await?),
        Backend::Instruct { transcriber, .. } => {
            Box::pin(transcribe_with(transcriber, samples)).await
        }
        Backend::Unprepared => Err(anyhow!("The transcription engine is not ready.")),
    }
}

/// Rate limits, server errors, and dropped connections are worth another
/// try. Sign-in, key, and request-shape errors are not.
pub fn is_retryable(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<CloudError>() {
        Some(CloudError::Service { status, .. }) => {
            *status == 429 || *status == 408 || *status >= 500
        }
        Some(CloudError::Unreachable | CloudError::InvalidResponse) => true,
        _ => false,
    }
}

/// Errors that would fail every remaining file the same way.
pub fn is_fatal(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<CloudError>(),
        Some(
            CloudError::SignInRequired
                | CloudError::SessionExpired
                | CloudError::MissingApiKey(_)
                | CloudError::Service {
                    status: 401 | 403,
                    ..
                }
        )
    )
}
