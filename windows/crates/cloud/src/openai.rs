//! OpenAI `/v1/audio/transcriptions` (Fast Mode cloud models, CLI).
//!
//! Audio is trimmed, sent as 32 kbps MP3, and the connection is opened while
//! the user speaks.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::CloudError;
use crate::http;
use crate::multipart::Multipart;
use crate::upload::{self, UploadFormat};

const ENDPOINT: &str = "https://api.openai.com/v1/audio/transcriptions";
/// The Mac app's resource timeout (45 s between bytes, 90 s overall).
const TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone)]
pub struct OpenAiTranscriber {
    inner: Arc<Inner>,
}

struct Inner {
    endpoint: String,
    key: Key,
}

enum Key {
    /// Read from `whisprgo_core::secrets` at request time.
    Stored,
    #[cfg(test)]
    Fixed(Option<String>),
}

#[derive(Deserialize)]
struct TranscriptionResponse {
    text: String,
}

impl OpenAiTranscriber {
    /// Uses the OpenAI key from `whisprgo_core::secrets` at request time.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                endpoint: ENDPOINT.into(),
                key: Key::Stored,
            }),
        }
    }

    #[cfg(test)]
    fn with_endpoint(endpoint: String, api_key: Option<&str>) -> Self {
        Self {
            inner: Arc::new(Inner {
                endpoint,
                key: Key::Fixed(api_key.map(Into::into)),
            }),
        }
    }

    fn api_key(&self) -> Result<String, CloudError> {
        let key = match &self.inner.key {
            Key::Stored => whisprgo_core::secrets::openai_api_key(),
            #[cfg(test)]
            Key::Fixed(key) => key.clone(),
        };
        key.map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
            .ok_or(CloudError::MissingApiKey("OpenAI transcription"))
    }

    /// Opens the HTTPS connection ahead of the upload. The HEAD carries no
    /// API key.
    pub fn prewarm(&self) {
        http::prewarm(&self.inner.endpoint);
    }

    /// Transcribes 16 kHz mono samples with `model` (e.g. `gpt-transcribe`).
    pub async fn transcribe(&self, samples: &[f32], model: &str) -> Result<String, CloudError> {
        let api_key = self.api_key()?;
        let speech = upload::trim_silence(samples).to_vec();
        let audio = upload::encode_off_thread(speech, UploadFormat::Mp3).await;
        let (content_type, body) = Multipart::new("WhisprGo", audio.bytes.len())
            .field("model", model)
            .field("response_format", "json")
            .file("file", &audio)
            .finish();

        let request = http::client()
            .post(&self.inner.endpoint)
            .timeout(TIMEOUT)
            .bearer_auth(api_key)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body);
        let (status, _, body) = http::send(request).await?;
        if !(200..300).contains(&status) {
            let message = http::api_error_message(&body)
                .unwrap_or_else(|| format!("OpenAI returned HTTP {status}."));
            return Err(CloudError::Service { status, message });
        }
        let decoded: TranscriptionResponse =
            serde_json::from_slice(&body).map_err(|_| CloudError::InvalidResponse)?;
        Ok(whisprgo_core::sanitizer::sanitize(&decoded.text))
    }
}

impl Default for OpenAiTranscriber {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::OpenAiTranscriber;
    use crate::CloudError;
    use crate::test_support::{MockResponse, MockServer, block_on};
    use crate::upload::encode_wav;

    fn speech() -> Vec<f32> {
        (0..32_000)
            .map(|index| (index as f32 * 0.06).sin() * 0.3)
            .collect()
    }

    #[test]
    fn transcription_uploads_mp3_with_model_and_bearer_key() {
        let server =
            MockServer::start(|_| MockResponse::json(200, r#"{"text":"  Ready. [BLANK_AUDIO] "}"#));
        let client = OpenAiTranscriber::with_endpoint(
            server.url("/v1/audio/transcriptions"),
            Some("test-key"),
        );
        let text = block_on(client.transcribe(&speech(), "gpt-4o-transcribe")).unwrap();
        assert_eq!(text, "Ready.");

        let calls = server.calls();
        assert_eq!(calls.len(), 1);
        let request = &calls[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/audio/transcriptions");
        assert_eq!(request.header("authorization"), Some("Bearer test-key"));
        let content_type = request.header("content-type").unwrap();
        assert!(
            content_type.starts_with("multipart/form-data; boundary=WhisprGo-"),
            "{content_type}"
        );
        let prefix =
            String::from_utf8_lossy(&request.body[..request.body.len().min(600)]).into_owned();
        assert!(prefix.contains("name=\"model\"\r\n\r\ngpt-4o-transcribe\r\n"));
        assert!(prefix.contains("name=\"response_format\"\r\n\r\njson\r\n"));
        assert!(prefix.contains(r#"filename="dictation.mp3""#));
        assert!(prefix.contains("Content-Type: audio/mpeg"));
        assert!(request.body.len() < encode_wav(&speech()).len() / 2);
    }

    #[test]
    fn errors_use_the_api_message_or_the_status() {
        let server = MockServer::start(|request| match request.path_only() {
            "/bad-key" => MockResponse::json(
                401,
                r#"{"error":{"message":"Incorrect API key provided."}}"#,
            ),
            "/down" => MockResponse::status(502),
            _ => MockResponse::json(200, r#"{"unexpected":true}"#),
        });
        let transcribe = |path: &str| {
            block_on(
                OpenAiTranscriber::with_endpoint(server.url(path), Some("k"))
                    .transcribe(&speech(), "m"),
            )
        };
        assert_eq!(
            transcribe("/bad-key"),
            Err(CloudError::Service {
                status: 401,
                message: "Incorrect API key provided.".into()
            })
        );
        assert_eq!(
            transcribe("/down"),
            Err(CloudError::Service {
                status: 502,
                message: "OpenAI returned HTTP 502.".into()
            })
        );
        assert_eq!(transcribe("/garbage"), Err(CloudError::InvalidResponse));
    }

    #[test]
    fn missing_key_and_unreachable_service() {
        let client = OpenAiTranscriber::with_endpoint("http://127.0.0.1:9/".into(), None);
        assert_eq!(
            block_on(client.transcribe(&speech(), "m")),
            Err(CloudError::MissingApiKey("OpenAI transcription"))
        );
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let client =
            OpenAiTranscriber::with_endpoint(format!("http://127.0.0.1:{port}/"), Some("k"));
        assert_eq!(
            block_on(client.transcribe(&speech(), "m")),
            Err(CloudError::Unreachable)
        );
    }
}
