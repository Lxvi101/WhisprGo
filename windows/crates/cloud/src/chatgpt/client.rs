//! Transcribes dictation with the signed-in ChatGPT account.
//!
//! Latency work, in order of impact:
//! - Audio is uploaded as 32 kbps MP3 instead of WAV (about 8× smaller).
//! - Silence before and after speech is trimmed before encoding.
//! - `prewarm()` opens the TLS connection while the user is still speaking,
//!   and the shared client reuses it for the upload.
//! - Tokens stay in memory and are renewed ahead of expiry, never inline
//!   unless the server rejects one.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde::Deserialize;

use super::ChatGptAuth;
use super::credentials::{ChatGptError, Credentials};
use crate::CloudError;
use crate::http;
use crate::multipart::Multipart;
use crate::upload::{self, AudioUpload, UploadFormat};

const ENDPOINT: &str = "https://chatgpt.com/backend-api/transcribe";
/// The Mac app's resource timeout (60 s between bytes, 120 s overall).
const TIMEOUT: Duration = Duration::from_secs(120);

const MP3: u8 = 0;
const WAV: u8 = 1;

/// The upload format ChatGPT accepted, for the rest of the process. The
/// endpoint's formats are undocumented: MP3 first, WAV once MP3 is refused.
static PREFERRED_FORMAT: LazyLock<Arc<AtomicU8>> = LazyLock::new(|| Arc::new(AtomicU8::new(MP3)));

#[derive(Clone)]
pub struct ChatGptTranscriber {
    inner: Arc<Inner>,
}

struct Inner {
    auth: ChatGptAuth,
    endpoint: String,
    preferred_format: Arc<AtomicU8>,
}

#[derive(Deserialize)]
struct TranscriptionResponse {
    text: String,
}

impl ChatGptTranscriber {
    pub const MODEL_IDENTIFIER: &'static str = "chatgpt.transcribe";
    pub const DISPLAY_NAME: &'static str = "ChatGPT";

    pub fn new(auth: ChatGptAuth) -> Self {
        Self::with_endpoint(auth, ENDPOINT.into(), PREFERRED_FORMAT.clone())
    }

    fn with_endpoint(auth: ChatGptAuth, endpoint: String, preferred_format: Arc<AtomicU8>) -> Self {
        Self {
            inner: Arc::new(Inner {
                auth,
                endpoint,
                preferred_format,
            }),
        }
    }

    /// Opens the HTTPS connection ahead of the upload (the server answers the
    /// credential-free HEAD with 405).
    pub fn prewarm(&self) {
        http::prewarm(&self.inner.endpoint);
    }

    /// Trims silence, compresses, uploads with the session token; a 401 renews
    /// once and retries. `SessionExpired`/`SignInRequired` mean signed out.
    pub async fn transcribe(&self, samples: &[f32]) -> Result<String, CloudError> {
        let speech = upload::trim_silence(samples).to_vec();
        let format = match self.inner.preferred_format.load(Ordering::Relaxed) {
            WAV => UploadFormat::Wav,
            _ => UploadFormat::Mp3,
        };
        // Encoding and a possible token renewal overlap.
        let (audio, credentials) = tokio::join!(
            upload::encode_off_thread(speech.clone(), format),
            self.inner.auth.valid_credentials()
        );
        let credentials = credentials?;
        match self.upload(&audio, credentials).await {
            Err(ChatGptError::Service(status @ (400 | 415)))
                if audio.format() == UploadFormat::Mp3 =>
            {
                log::info!("ChatGPT refused MP3 audio (HTTP {status}); retrying with WAV");
                let wav = upload::encode_off_thread(speech, UploadFormat::Wav).await;
                let credentials = self.inner.auth.valid_credentials().await?;
                let result = self.upload(&wav, credentials).await;
                if result.is_ok() {
                    self.inner.preferred_format.store(WAV, Ordering::Relaxed);
                }
                Ok(result?)
            }
            result => Ok(result?),
        }
    }

    async fn upload(
        &self,
        audio: &AudioUpload,
        credentials: Credentials,
    ) -> Result<String, ChatGptError> {
        let (content_type, body) = Multipart::new("WhisprGo-ChatGPT", audio.bytes.len())
            .file("file", audio)
            .finish();
        match self.send(&content_type, body.clone(), &credentials).await {
            Err(ChatGptError::Service(401)) => {
                let renewed = self
                    .inner
                    .auth
                    .credentials_after_rejecting(&credentials.access_token)
                    .await?;
                self.send(&content_type, body, &renewed).await
            }
            result => result,
        }
    }

    async fn send(
        &self,
        content_type: &str,
        body: Vec<u8>,
        credentials: &Credentials,
    ) -> Result<String, ChatGptError> {
        let request = http::client()
            .post(&self.inner.endpoint)
            .timeout(TIMEOUT)
            .bearer_auth(&credentials.access_token)
            .header("ChatGPT-Account-Id", &credentials.account_id)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .header(reqwest::header::USER_AGENT, "WhisprGo")
            .header("originator", "codex_dictation")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body);
        let response = request.send().await.map_err(|error| {
            log::warn!("ChatGPT transcription request failed: {error}");
            ChatGptError::Unreachable
        })?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .await
            .map_err(|_| ChatGptError::Unreachable)?;
        if status != 200 {
            return Err(ChatGptError::Service(status));
        }
        let decoded: TranscriptionResponse =
            serde_json::from_slice(&body).map_err(|_| ChatGptError::InvalidResponse)?;
        Ok(whisprgo_core::sanitizer::sanitize(&decoded.text))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

    use serde_json::json;

    use super::{ChatGptTranscriber, MP3, WAV};
    use crate::CloudError;
    use crate::chatgpt::ChatGptAuth;
    use crate::chatgpt::auth::tests::{auth, credentials};
    use crate::chatgpt::credentials::AUTH_CLAIM;
    use crate::chatgpt::credentials::tests::MemoryStore;
    use crate::test_support::{MockResponse, MockServer, block_on, jwt};
    use crate::upload::encode_wav;
    use crate::upload::tests::speech_samples;

    fn transcriber(auth: ChatGptAuth, server: &MockServer) -> ChatGptTranscriber {
        ChatGptTranscriber::with_endpoint(
            auth,
            server.url("/backend-api/transcribe"),
            Arc::new(AtomicU8::new(MP3)),
        )
    }

    #[test]
    fn transcription_uploads_compressed_audio_with_account_headers() {
        let server =
            MockServer::start(|_| MockResponse::json(200, r#"{"text":"  Ship it on Friday.  "}"#));
        let session = credentials(86_400.0);
        let store = Arc::new(MemoryStore::with(Some(session.clone())));
        let client = transcriber(auth(&store, &server), &server);
        let text = block_on(client.transcribe(&speech_samples(2.0))).unwrap();
        assert_eq!(text, "Ship it on Friday.");

        let calls = server.calls();
        assert_eq!(calls.len(), 1);
        let request = &calls[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/backend-api/transcribe");
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {}", session.access_token).as_str())
        );
        assert_eq!(request.header("chatgpt-account-id"), Some("acct"));
        assert_eq!(request.header("originator"), Some("codex_dictation"));
        assert_eq!(request.header("accept"), Some("application/json"));
        assert_eq!(request.header("user-agent"), Some("WhisprGo"));
        assert!(
            request
                .header("content-type")
                .unwrap()
                .starts_with("multipart/form-data; boundary=WhisprGo-ChatGPT-")
        );
        let prefix = String::from_utf8_lossy(&request.body[..400]).into_owned();
        assert!(prefix.contains("name=\"file\"; filename=\"dictation.mp3\""));
        assert!(prefix.contains("Content-Type: audio/mpeg"));
        assert!(
            request.body.len() < encode_wav(&speech_samples(2.0)).len() / 4,
            "MP3 is far smaller than WAV"
        );
    }

    #[test]
    fn rejected_token_is_renewed_and_the_upload_retried_once() {
        let uploads = Arc::new(AtomicUsize::new(0));
        let counted = uploads.clone();
        let server = MockServer::start(move |request| {
            if request.path == "/oauth/token" {
                return MockResponse::json(
                    200,
                    &json!({
                        "access_token": jwt(json!({AUTH_CLAIM: {"chatgpt_account_id": "acct"}, "n": 2})),
                        "refresh_token": "rotated",
                    })
                    .to_string(),
                );
            }
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                MockResponse::json(401, "{}")
            } else {
                MockResponse::json(200, r#"{"text":"Retried."}"#)
            }
        });
        let store = Arc::new(MemoryStore::with(Some(credentials(86_400.0))));
        let client = transcriber(auth(&store, &server), &server);
        assert_eq!(
            block_on(client.transcribe(&speech_samples(1.0))).unwrap(),
            "Retried."
        );
        assert_eq!(uploads.load(Ordering::SeqCst), 2);
        let calls = server.calls();
        assert_eq!(
            calls
                .iter()
                .map(|request| request.path.as_str())
                .collect::<Vec<_>>(),
            [
                "/backend-api/transcribe",
                "/oauth/token",
                "/backend-api/transcribe"
            ]
        );
        assert_ne!(
            calls[0].header("authorization"),
            calls[2].header("authorization")
        );
        assert_eq!(
            store.saved.lock().as_ref().unwrap().refresh_token,
            "rotated"
        );
    }

    #[test]
    fn second_rejection_is_reported_as_the_service_error() {
        let server = MockServer::start(|request| {
            match request.path.as_str() {
            "/oauth/token" => MockResponse::json(
                200,
                &json!({"access_token": jwt(json!({AUTH_CLAIM: {"chatgpt_account_id": "acct"}, "n": 3}))}).to_string(),
            ),
            _ => MockResponse::json(401, "{}"),
        }
        });
        let store = Arc::new(MemoryStore::with(Some(credentials(86_400.0))));
        let client = transcriber(auth(&store, &server), &server);
        let error = block_on(client.transcribe(&speech_samples(1.0))).unwrap_err();
        assert_eq!(
            error,
            CloudError::Service {
                status: 401,
                message: "ChatGPT rejected the sign-in. Sign in again in Settings.".into()
            }
        );
        assert_eq!(server.calls().len(), 3, "one renewal, one retry");
    }

    #[test]
    fn rate_limit_is_reported_clearly() {
        let server = MockServer::start(|_| MockResponse::json(429, "{}"));
        let store = Arc::new(MemoryStore::with(Some(credentials(86_400.0))));
        let error =
            block_on(transcriber(auth(&store, &server), &server).transcribe(&speech_samples(1.0)))
                .unwrap_err();
        assert!(matches!(error, CloudError::Service { status: 429, .. }));
        assert!(error.to_string().contains("limit"));
    }

    #[test]
    fn signed_out_transcription_asks_for_sign_in() {
        let server = MockServer::start(|_| panic!("no request expected"));
        let store = Arc::new(MemoryStore::with(None));
        let result =
            block_on(transcriber(auth(&store, &server), &server).transcribe(&speech_samples(1.0)));
        assert_eq!(result, Err(CloudError::SignInRequired));
    }

    #[test]
    fn expired_session_is_reported() {
        let server = MockServer::start(|_| MockResponse::json(400, r#"{"error":"invalid_grant"}"#));
        let store = Arc::new(MemoryStore::with(Some(credentials(10.0))));
        let result =
            block_on(transcriber(auth(&store, &server), &server).transcribe(&speech_samples(1.0)));
        assert_eq!(result, Err(CloudError::SessionExpired));
        assert!(
            server
                .calls()
                .iter()
                .all(|request| request.path == "/oauth/token")
        );
    }

    #[test]
    fn refused_mp3_is_retried_once_as_wav_and_remembered() {
        let server = MockServer::start(|request| {
            if request.body_text().contains("filename=\"dictation.mp3\"") {
                MockResponse::json(415, r#"{"detail":"Unsupported audio"}"#)
            } else {
                assert!(
                    request
                        .body_text()
                        .contains("Content-Type: audio/wav\r\n\r\nRIFF")
                );
                MockResponse::json(200, r#"{"text":"From WAV."}"#)
            }
        });
        let store = Arc::new(MemoryStore::with(Some(credentials(86_400.0))));
        let client = transcriber(auth(&store, &server), &server);
        assert_eq!(
            block_on(client.transcribe(&speech_samples(1.0))).unwrap(),
            "From WAV."
        );
        assert_eq!(client.inner.preferred_format.load(Ordering::Relaxed), WAV);
        assert_eq!(server.calls().len(), 2);
        // Later dictations go straight to WAV.
        assert_eq!(
            block_on(client.transcribe(&speech_samples(1.0))).unwrap(),
            "From WAV."
        );
        assert_eq!(server.calls().len(), 3);
    }

    #[test]
    fn mp3_rejection_is_not_remembered_when_wav_fails_too() {
        let server = MockServer::start(|_| MockResponse::json(400, "{}"));
        let store = Arc::new(MemoryStore::with(Some(credentials(86_400.0))));
        let client = transcriber(auth(&store, &server), &server);
        let error = block_on(client.transcribe(&speech_samples(1.0))).unwrap_err();
        assert!(matches!(error, CloudError::Service { status: 400, .. }));
        assert_eq!(client.inner.preferred_format.load(Ordering::Relaxed), MP3);
        assert_eq!(server.calls().len(), 2);
    }

    #[test]
    fn unreadable_responses_and_unreachable_service() {
        let server = MockServer::start(|_| MockResponse::json(200, "not json"));
        let store = Arc::new(MemoryStore::with(Some(credentials(86_400.0))));
        let client = transcriber(auth(&store, &server), &server);
        assert_eq!(
            block_on(client.transcribe(&speech_samples(1.0))),
            Err(CloudError::InvalidResponse)
        );

        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let offline = ChatGptTranscriber::with_endpoint(
            auth(&store, &server),
            format!("http://127.0.0.1:{port}/backend-api/transcribe"),
            Arc::new(AtomicU8::new(MP3)),
        );
        assert_eq!(
            block_on(offline.transcribe(&speech_samples(1.0))),
            Err(CloudError::Unreachable)
        );
    }
}
