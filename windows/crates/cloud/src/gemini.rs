//! Gemini 3.5 Transcribe (Smart mode) for Gemini Pro.
//!
//! Latency work, in order of impact:
//! - The audio is sent inline with the transcription request: one round trip
//!   instead of a resumable upload followed by the request, and Google keeps
//!   no uploaded file.
//! - Audio is 32 kbps MP3 instead of WAV, and silence before and after speech
//!   is trimmed first.
//! - `prewarm()` opens the TLS connection while the user is still speaking.
//!
//! If Google rejects inline audio, the request is repeated through the Files
//! API with WAV, and later dictations with the same key go straight there.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::Engine;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use whisprgo_core::ContextSnapshot;

use crate::CloudError;
use crate::http;
use crate::upload::{self, AudioUpload, UploadFormat};

pub const MODEL: &str = "gemini-3.5-transcribe";
/// Inline requests are limited in size. Longer recordings use the upload.
const INLINE_AUDIO_LIMIT: usize = 14 * 1_024 * 1_024;
/// Statuses that mean the inline form itself was refused, so the Files API
/// may still succeed.
const INLINE_REJECTION_STATUSES: [u16; 3] = [400, 413, 415];
const MAX_VOCABULARY: usize = 100;

const BASE: &str = "https://generativelanguage.googleapis.com";
const INTERACTION_TIMEOUT: Duration = Duration::from_secs(120);
const UPLOAD_START_TIMEOUT: Duration = Duration::from_secs(30);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const DELETE_TIMEOUT: Duration = Duration::from_secs(15);

/// SHA-256 of every API key whose inline audio was refused while the Files
/// API worked. Remembered until the app restarts.
static INLINE_REJECTED: LazyLock<Mutex<HashSet<[u8; 32]>>> = LazyLock::new(Default::default);

#[derive(Clone)]
pub struct GeminiTranscriber {
    inner: Arc<Inner>,
}

struct Inner {
    api_key: String,
    key_fingerprint: [u8; 32],
    interactions: String,
    upload: String,
    files_base: reqwest::Url,
    /// Only tests trust a non-Google upload origin.
    trusted_upload_origin: Option<String>,
}

impl GeminiTranscriber {
    /// Fails with `MissingApiKey` when no Google key is stored.
    pub fn new() -> Result<Self, CloudError> {
        let api_key = whisprgo_core::secrets::google_api_key()
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
            .ok_or(CloudError::MissingApiKey("Gemini Pro"))?;
        Ok(Self::with_base(BASE, api_key, None))
    }

    fn with_base(base: &str, api_key: String, trusted_upload_origin: Option<String>) -> Self {
        let key_fingerprint = Sha256::digest(api_key.as_bytes()).into();
        let files_base =
            reqwest::Url::parse(&format!("{base}/v1beta/")).expect("valid Gemini base URL");
        Self {
            inner: Arc::new(Inner {
                api_key,
                key_fingerprint,
                interactions: format!("{base}/v1beta/interactions"),
                upload: format!("{base}/upload/v1beta/files"),
                files_base,
                trusted_upload_origin,
            }),
        }
    }

    /// Opens the HTTPS connection ahead of the request. The HEAD carries no
    /// API key.
    pub fn prewarm(&self) {
        http::prewarm(&self.inner.interactions);
    }

    /// Inline compressed audio in one request; falls back to a Files API WAV
    /// upload when Google refuses inline audio (400/413/415), remembering that
    /// for the rest of the process. Deletes an uploaded file in the background.
    pub async fn transcribe(
        &self,
        samples: &[f32],
        vocabulary: &[String],
    ) -> Result<String, CloudError> {
        let vocabulary = &vocabulary[..vocabulary.len().min(MAX_VOCABULARY)];
        let speech = upload::trim_silence(samples).to_vec();

        let mut inline_was_rejected = false;
        if !self.uses_upload_only() {
            let audio = upload::encode_off_thread(speech.clone(), UploadFormat::Mp3).await;
            if audio.bytes.len() <= INLINE_AUDIO_LIMIT {
                match self
                    .create_interaction(AudioInput::inline(&audio), vocabulary)
                    .await
                {
                    Err(CloudError::Service { status, .. })
                        if INLINE_REJECTION_STATUSES.contains(&status) =>
                    {
                        log::info!(
                            "Gemini refused inline audio (HTTP {status}); using the Files API"
                        );
                        inline_was_rejected = true;
                    }
                    result => return result,
                }
            }
        }

        let wav = upload::encode_off_thread(speech, UploadFormat::Wav).await;
        let file = self.upload(wav.bytes).await?;
        // Cleanup runs on success, failure, and cancellation (drop), but a
        // slow DELETE never holds back finished text or an error.
        let _cleanup = DeleteOnDrop {
            inner: self.inner.clone(),
            name: file.name.clone(),
        };
        let text = self
            .create_interaction(
                AudioInput {
                    kind: "audio",
                    uri: Some(file.uri.clone()),
                    data: None,
                    mime_type: file.mime_type.clone(),
                },
                vocabulary,
            )
            .await?;
        // Only a rejection that the upload then got past proves inline audio
        // is the problem. Skip the extra round trip from now on.
        if inline_was_rejected {
            INLINE_REJECTED.lock().insert(self.inner.key_fingerprint);
        }
        Ok(text)
    }

    fn uses_upload_only(&self) -> bool {
        INLINE_REJECTED.lock().contains(&self.inner.key_fingerprint)
    }

    async fn upload(&self, wav: Vec<u8>) -> Result<GeminiFile, CloudError> {
        let start = http::client()
            .post(&self.inner.upload)
            .timeout(UPLOAD_START_TIMEOUT)
            .header("x-goog-api-key", &self.inner.api_key)
            .header("X-Goog-Upload-Protocol", "resumable")
            .header("X-Goog-Upload-Command", "start")
            .header("X-Goog-Upload-Header-Content-Length", wav.len().to_string())
            .header("X-Goog-Upload-Header-Content-Type", "audio/wav")
            .json(&UploadMetadata {
                file: FileMetadata {
                    display_name: "WhisprGo dictation",
                },
            });
        let (status, headers, body) = http::send(start).await?;
        valid_status(status, &body)?;
        let upload_url = headers
            .get("x-goog-upload-url")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| reqwest::Url::parse(value).ok())
            .filter(|url| self.is_trusted_upload_url(url))
            .ok_or_else(|| invalid_upload(status))?;

        let upload = http::client()
            .post(upload_url)
            .timeout(UPLOAD_TIMEOUT)
            .header("X-Goog-Upload-Offset", "0")
            .header("X-Goog-Upload-Command", "upload, finalize")
            .body(wav);
        let (status, _, body) = http::send(upload).await?;
        valid_status(status, &body)?;
        serde_json::from_slice::<UploadEnvelope>(&body)
            .ok()
            .map(|envelope| envelope.file)
            .filter(|file| !file.name.is_empty() && !file.uri.is_empty())
            .ok_or_else(|| invalid_upload(status))
    }

    fn is_trusted_upload_url(&self, url: &reqwest::Url) -> bool {
        if let Some(origin) = &self.inner.trusted_upload_origin {
            return url.origin().ascii_serialization() == *origin;
        }
        url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| host == "googleapis.com" || host.ends_with(".googleapis.com"))
    }

    async fn create_interaction(
        &self,
        input: AudioInput,
        vocabulary: &[String],
    ) -> Result<String, CloudError> {
        let request = InteractionRequest {
            model: MODEL,
            input: [input],
            generation_config: GenerationConfig {
                transcription_config: TranscriptionConfig {
                    custom_vocabulary: (!vocabulary.is_empty()).then_some(vocabulary),
                    mode: "smart",
                },
            },
        };
        // serde_json never escapes slashes, so base64 audio stays compact.
        let request = http::client()
            .post(&self.inner.interactions)
            .timeout(INTERACTION_TIMEOUT)
            .header("x-goog-api-key", &self.inner.api_key)
            .json(&request);
        let (status, _, body) = http::send(request).await?;
        valid_status(status, &body)?;
        let decoded: InteractionResponse =
            serde_json::from_slice(&body).map_err(|_| CloudError::InvalidResponse)?;
        if matches!(decoded.status.as_deref(), Some("failed" | "cancelled")) {
            return Err(CloudError::Service {
                status,
                message: "Google could not complete the transcription.".into(),
            });
        }
        let output: String = decoded
            .steps
            .iter()
            .filter(|step| step.kind == "model_output")
            .flat_map(|step| step.content.iter().flatten())
            .filter(|content| content.kind == "text")
            .filter_map(|content| content.text.as_deref())
            .collect();
        let cleaned = whisprgo_core::sanitizer::sanitize(&output);
        if cleaned.is_empty() {
            return Err(CloudError::Service {
                status,
                message: "Gemini completed the request but returned no transcript.".into(),
            });
        }
        Ok(cleaned)
    }
}

impl Inner {
    async fn delete(&self, name: &str) {
        if name.contains("..") {
            return;
        }
        let Ok(url) = self.files_base.join(name) else {
            return;
        };
        if url.origin() != self.files_base.origin() {
            return;
        }
        let request = http::client()
            .delete(url)
            .timeout(DELETE_TIMEOUT)
            .header("x-goog-api-key", &self.api_key);
        if let Err(error) = request.send().await {
            log::debug!("Deleting the Gemini upload failed: {error}");
        }
    }
}

/// Requests deletion of an uploaded file when dropped, on the shared runtime,
/// so cancelling the dictation does not cancel the deletion.
struct DeleteOnDrop {
    inner: Arc<Inner>,
    name: String,
}

impl Drop for DeleteOnDrop {
    fn drop(&mut self) {
        let inner = self.inner.clone();
        let name = std::mem::take(&mut self.name);
        whisprgo_core::rt::spawn(async move { inner.delete(&name).await });
    }
}

fn valid_status(status: u16, body: &[u8]) -> Result<(), CloudError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let message =
        http::api_error_message(body).unwrap_or_else(|| format!("Google returned HTTP {status}."));
    Err(CloudError::Service { status, message })
}

fn invalid_upload(status: u16) -> CloudError {
    CloudError::Service {
        status,
        message: "Google did not accept the audio upload.".into(),
    }
}

#[derive(Serialize)]
struct UploadMetadata<'a> {
    file: FileMetadata<'a>,
}

#[derive(Serialize)]
struct FileMetadata<'a> {
    display_name: &'a str,
}

#[derive(Deserialize)]
struct UploadEnvelope {
    file: GeminiFile,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiFile {
    name: String,
    uri: String,
    mime_type: String,
}

#[derive(Serialize)]
struct InteractionRequest<'a> {
    model: &'a str,
    input: [AudioInput; 1],
    generation_config: GenerationConfig<'a>,
}

/// Audio is either a Files API reference (`uri`) or base64 `data`. The unused
/// one is omitted from the JSON.
#[derive(Serialize)]
struct AudioInput {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    mime_type: String,
}

impl AudioInput {
    fn inline(audio: &AudioUpload) -> Self {
        // Gemini documents MP3 as `audio/mp3`.
        let mime_type = match audio.format() {
            UploadFormat::Mp3 => "audio/mp3",
            UploadFormat::Wav => "audio/wav",
        };
        Self {
            kind: "audio",
            uri: None,
            data: Some(base64::engine::general_purpose::STANDARD.encode(&audio.bytes)),
            mime_type: mime_type.into(),
        }
    }
}

#[derive(Serialize)]
struct GenerationConfig<'a> {
    transcription_config: TranscriptionConfig<'a>,
}

#[derive(Serialize)]
struct TranscriptionConfig<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_vocabulary: Option<&'a [String]>,
    mode: &'a str,
}

#[derive(Deserialize)]
struct InteractionResponse {
    status: Option<String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    #[serde(rename = "type")]
    kind: String,
    content: Option<Vec<StepContent>>,
}

#[derive(Deserialize)]
struct StepContent {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

static EDGE_WHITESPACE_OR_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\s\p{P}]+|[\s\p{P}]+$").unwrap());
static EDGE_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\p{P}+|\p{P}+$").unwrap());
static DECIMAL_DIGIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Nd}").unwrap());
static UPPERCASE_LETTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Lu}\p{Lt}]").unwrap());

fn is_newline(character: char) -> bool {
    matches!(
        character,
        '\n' | '\u{000B}' | '\u{000C}' | '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}'
    )
}

/// Case- and diacritic-insensitive key for de-duplication.
fn fold(value: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    use unicode_normalization::char::is_combining_mark;
    value
        .nfd()
        .filter(|character| !is_combining_mark(*character))
        .collect::<String>()
        .to_lowercase()
}

/// At most 100 custom-vocabulary hints from the profile text and context.
pub fn gemini_vocabulary(profile_text: &str, context: Option<&ContextSnapshot>) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut append = |candidate: &str, result: &mut Vec<String>| {
        let value = EDGE_WHITESPACE_OR_PUNCTUATION.replace_all(candidate, "");
        if !(2..=100).contains(&value.chars().count()) {
            return;
        }
        if seen.insert(fold(&value)) {
            result.push(value.into_owned());
        }
    };

    for term in profile_text
        .split(|character| is_newline(character) || character == ',' || character == ';')
    {
        append(term, &mut result);
    }

    let Some(context) = context.filter(|_| result.len() < MAX_VOCABULARY) else {
        result.truncate(MAX_VOCABULARY);
        return result;
    };

    append(&context.application_name, &mut result);
    append(
        context.window_title.as_deref().unwrap_or_default(),
        &mut result,
    );

    let text = [
        context.text_before_cursor.as_str(),
        &context.selected_text,
        &context.text_after_cursor,
        &context.nearby_text,
    ]
    .join("\n");

    for raw_token in text.split(char::is_whitespace) {
        let token = EDGE_PUNCTUATION.replace_all(raw_token, "");
        if token.chars().count() < 3 {
            continue;
        }
        let contains_digit = DECIMAL_DIGIT.is_match(&token);
        let mut characters = token.chars();
        let starts_uppercase = characters
            .next()
            .is_some_and(|first| UPPERCASE_LETTER.is_match(first.encode_utf8(&mut [0; 4])));
        let has_internal_uppercase = UPPERCASE_LETTER.is_match(characters.as_str());
        let contains_identifier_punctuation = token.contains(['@', '.', '_', '/', '-']);
        if contains_digit
            || starts_uppercase
            || contains_identifier_punctuation
            || has_internal_uppercase
        {
            append(&token, &mut result);
        }
        if result.len() == MAX_VOCABULARY {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use base64::Engine;
    use futures::FutureExt;
    use tokio::sync::Notify;
    use whisprgo_core::ContextSnapshot;

    use super::{GeminiTranscriber, gemini_vocabulary};
    use crate::CloudError;
    use crate::test_support::{MockRequest, MockResponse, MockServer, block_on};

    const DONE: &str = r#"{"status":"completed","steps":[{"type":"user_input"},{"type":"model_output","content":[{"type":"text","text":"Ready."}]}]}"#;

    fn speech() -> Vec<f32> {
        (0..32_000)
            .map(|index| (index as f32 * 0.06).sin() * 0.3)
            .collect()
    }

    fn client(server: &MockServer, key: &str) -> GeminiTranscriber {
        GeminiTranscriber::with_base(&server.base, key.into(), Some(server.base.clone()))
    }

    fn unique_key(name: &str) -> String {
        format!("{name}-{}", uuid::Uuid::new_v4())
    }

    /// The Files API flow of the Mac tests, against `base`.
    fn files_api(request: &MockRequest, base: &str, file: &str) -> Option<MockResponse> {
        match (request.method.as_str(), request.path_only()) {
            ("POST", "/upload/v1beta/files") => Some(
                MockResponse::json(200, "{}")
                    .header("X-Goog-Upload-URL", &format!("{base}/upload-session/test")),
            ),
            ("POST", "/upload-session/test") => Some(MockResponse::json(
                200,
                &format!(
                    r#"{{"file":{{"name":"files/{file}","uri":"{base}/v1beta/files/{file}","mimeType":"audio/wav"}}}}"#
                ),
            )),
            _ => None,
        }
    }

    #[test]
    fn sends_trimmed_mp3_inline_in_one_request() {
        let server = MockServer::start(|_| MockResponse::json(200, DONE));
        let silence = vec![0.0_f32; 32_000];
        let samples = [silence.as_slice(), &speech(), &silence].concat();
        let text = block_on(client(&server, "test-key").transcribe(&samples, &[])).unwrap();
        assert_eq!(text, "Ready.");

        let calls = server.calls();
        assert_eq!(calls.len(), 1);
        let request = &calls[0];
        assert_eq!(request.path, "/v1beta/interactions");
        assert_eq!(request.header("x-goog-api-key"), Some("test-key"));
        let json = request.json();
        assert_eq!(json["model"], "gemini-3.5-transcribe");
        assert_eq!(
            json["generation_config"]["transcription_config"]["mode"],
            "smart"
        );
        assert!(
            json["generation_config"]["transcription_config"]
                .get("custom_vocabulary")
                .is_none()
        );
        let input = &json["input"][0];
        assert_eq!(input["type"], "audio");
        assert_eq!(input["mime_type"], "audio/mp3");
        assert!(input.get("uri").is_none());
        let audio = base64::engine::general_purpose::STANDARD
            .decode(input["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(audio[0], 0xFF);
        // Six seconds of WAV would be 192 kB. Trimmed MP3 is far smaller.
        assert!(audio.len() < 20_000, "{}", audio.len());
        assert!(
            !request.body_text().contains("\\/"),
            "slashes are not escaped"
        );
    }

    #[test]
    fn server_error_on_inline_request_does_not_fall_back_to_upload() {
        let server =
            MockServer::start(|_| MockResponse::json(503, r#"{"error":{"message":"Overloaded"}}"#));
        let result =
            block_on(client(&server, &unique_key("overloaded")).transcribe(&speech(), &[]));
        assert_eq!(
            result,
            Err(CloudError::Service {
                status: 503,
                message: "Overloaded".into()
            })
        );
        assert_eq!(result.unwrap_err().to_string(), "Overloaded");
        assert_eq!(server.calls().len(), 1);
    }

    #[test]
    fn falls_back_to_upload_when_inline_audio_is_rejected_and_deletes_file() {
        let deletions = Arc::new(AtomicUsize::new(0));
        let counted = deletions.clone();
        let server = MockServer::start_async(move |request| {
            let counted = counted.clone();
            async move {
                let base = format!("http://{}", request.header("host").unwrap());
                if let Some(response) = files_api(&request, &base, "test-file") {
                    return response;
                }
                match request.path_only() {
                    "/v1beta/interactions" => {
                        let json = request.json();
                        let transcription = &json["generation_config"]["transcription_config"];
                        assert_eq!(transcription["custom_vocabulary"], serde_json::json!(["WhisprGo", "RØDE"]));
                        let input = &json["input"][0];
                        if input.get("data").is_some() {
                            assert!(input.get("uri").is_none());
                            return MockResponse::json(400, r#"{"error":{"message":"Inline audio is not supported."}}"#);
                        }
                        assert_eq!(input["uri"], format!("{base}/v1beta/files/test-file"));
                        assert_eq!(input["mime_type"], "audio/wav");
                        MockResponse::json(
                            200,
                            r#"{"status":"completed","steps":[{"type":"model_output","content":[{"type":"text","text":"I took the taxi."}]}]}"#,
                        )
                    }
                    "/v1beta/files/test-file" => {
                        assert_eq!(request.method, "DELETE");
                        counted.fetch_add(1, Ordering::SeqCst);
                        MockResponse::json(200, "{}")
                    }
                    path => panic!("unexpected {path}"),
                }
            }
            .boxed()
        });
        let key = unique_key("inline-rejected");
        let gemini = client(&server, &key);
        let samples: Vec<f32> = (0..16_000)
            .map(|index| (index as f32 * 0.06).sin() * 0.3)
            .collect();
        let vocabulary = vec!["WhisprGo".to_string(), "RØDE".to_string()];
        assert_eq!(
            block_on(gemini.transcribe(&samples, &vocabulary)).unwrap(),
            "I took the taxi."
        );
        // Once the upload got past a rejection, inline audio is not retried,
        // also by a new client with the same key.
        assert_eq!(
            block_on(client(&server, &key).transcribe(&samples, &vocabulary)).unwrap(),
            "I took the taxi."
        );
        block_on(async {
            for _ in 0..100 {
                if deletions.load(Ordering::SeqCst) == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert_eq!(deletions.load(Ordering::SeqCst), 2);

        let calls = server.calls();
        // First: rejected inline request, upload start, upload, request, delete.
        // Second: upload start, upload, request, delete.
        assert_eq!(calls.len(), 9);
        let start = &calls[1];
        assert_eq!(start.path, "/upload/v1beta/files");
        assert_eq!(start.header("x-goog-api-key"), Some(key.as_str()));
        assert_eq!(start.header("X-Goog-Upload-Protocol"), Some("resumable"));
        assert_eq!(start.header("X-Goog-Upload-Command"), Some("start"));
        assert_eq!(
            start.header("X-Goog-Upload-Header-Content-Type"),
            Some("audio/wav")
        );
        assert_eq!(
            start.json(),
            serde_json::json!({"file": {"display_name": "WhisprGo dictation"}})
        );
        let upload = &calls[2];
        assert!(upload.header("x-goog-api-key").is_none());
        assert_eq!(upload.header("X-Goog-Upload-Offset"), Some("0"));
        assert_eq!(
            upload.header("X-Goog-Upload-Command"),
            Some("upload, finalize")
        );
        assert_eq!(&upload.body[..4], b"RIFF");
        assert_eq!(
            start.header("X-Goog-Upload-Header-Content-Length"),
            Some(upload.body.len().to_string().as_str())
        );
        // Another key still tries inline audio first.
        let other = MockServer::start(|_| MockResponse::json(200, DONE));
        assert_eq!(
            block_on(client(&other, &unique_key("other")).transcribe(&samples, &[])).unwrap(),
            "Ready."
        );
        assert!(other.calls()[0].json()["input"][0].get("data").is_some());
    }

    #[test]
    fn payload_too_large_falls_back_but_failed_upload_is_not_remembered() {
        let server = MockServer::start(|request| {
            let base = format!("http://{}", request.header("host").unwrap());
            if let Some(response) = files_api(&request, &base, "big") {
                return response;
            }
            match request.path_only() {
                "/v1beta/interactions" => {
                    MockResponse::json(413, r#"{"error":{"message":"Too large."}}"#)
                }
                _ => MockResponse::json(200, "{}"),
            }
        });
        let key = unique_key("too-large");
        let result = block_on(client(&server, &key).transcribe(&speech(), &[]));
        // The Files API request failed too, so inline audio is not blamed.
        assert_eq!(
            result,
            Err(CloudError::Service {
                status: 413,
                message: "Too large.".into()
            })
        );
        assert!(
            !super::INLINE_REJECTED
                .lock()
                .contains(&client(&server, &key).inner.key_fingerprint)
        );
        let paths: Vec<String> = server
            .calls()
            .iter()
            .map(|request| request.path.clone())
            .collect();
        assert_eq!(
            paths[..4],
            [
                "/v1beta/interactions",
                "/upload/v1beta/files",
                "/upload-session/test",
                "/v1beta/interactions"
            ]
        );
    }

    #[test]
    fn untrusted_upload_url_is_refused() {
        let server = MockServer::start(|request| match request.path_only() {
            "/v1beta/interactions" => MockResponse::json(415, "{}"),
            _ => MockResponse::json(200, "{}")
                .header("X-Goog-Upload-URL", "https://attacker.example/upload"),
        });
        let gemini = client(&server, &unique_key("untrusted"));
        assert_eq!(
            block_on(gemini.transcribe(&speech(), &[])),
            Err(CloudError::Service {
                status: 200,
                message: "Google did not accept the audio upload.".into()
            })
        );
        assert_eq!(server.calls().len(), 2);

        let production = GeminiTranscriber::with_base(super::BASE, "k".into(), None);
        let trusted =
            |url: &str| production.is_trusted_upload_url(&reqwest::Url::parse(url).unwrap());
        assert!(trusted(
            "https://generativelanguage.googleapis.com/upload/v1beta/files?upload_id=1"
        ));
        assert!(!trusted("http://generativelanguage.googleapis.com/upload"));
        assert!(!trusted("https://googleapis.com.example/upload"));
        assert!(!trusted("https://evilgoogleapis.com/upload"));
    }

    #[test]
    fn empty_or_failed_transcripts_are_errors() {
        let server = MockServer::start(|request| match request.path_only() {
            "/failed" => MockResponse::json(200, r#"{"status":"failed","steps":[]}"#),
            "/empty" => MockResponse::json(
                200,
                r#"{"status":"completed","steps":[{"type":"model_output","content":[{"type":"text","text":"[BLANK_AUDIO]"}]}]}"#,
            ),
            _ => MockResponse::json(200, r#"{"status":"completed"}"#),
        });
        let run = |path: &str| {
            let gemini = GeminiTranscriber::with_base(&server.base, unique_key(path), None);
            let gemini = GeminiTranscriber {
                inner: Arc::new(super::Inner {
                    interactions: server.url(path),
                    ..Arc::try_unwrap(gemini.inner).ok().unwrap()
                }),
            };
            block_on(gemini.transcribe(&speech(), &[]))
        };
        assert_eq!(
            run("/failed"),
            Err(CloudError::Service {
                status: 200,
                message: "Google could not complete the transcription.".into()
            })
        );
        assert_eq!(
            run("/empty"),
            Err(CloudError::Service {
                status: 200,
                message: "Gemini completed the request but returned no transcript.".into()
            })
        );
        assert_eq!(run("/no-steps"), Err(CloudError::InvalidResponse));
    }

    /// The Mac `GeminiCleanupTests`: the mock withholds DELETE's response.
    /// Neither finished text nor an error may wait for remote cleanup.
    fn check_delivery(fail_interaction: bool) {
        let deletion_started = Arc::new(Notify::new());
        let release_deletion = Arc::new(Notify::new());
        let (started, release) = (deletion_started.clone(), release_deletion.clone());
        let server = MockServer::start_async(move |request| {
            let (started, release) = (started.clone(), release.clone());
            async move {
                let base = format!("http://{}", request.header("host").unwrap());
                if let Some(response) = files_api(&request, &base, "test") {
                    return response;
                }
                match request.path_only() {
                    "/v1beta/interactions" if request.body_text().contains(r#""data":"#) => {
                        MockResponse::json(
                            400,
                            r#"{"error":{"message":"Inline audio is not supported."}}"#,
                        )
                    }
                    "/v1beta/interactions" if fail_interaction => {
                        MockResponse::json(503, r#"{"error":{"message":"Unavailable"}}"#)
                    }
                    "/v1beta/interactions" => MockResponse::json(200, DONE),
                    "/v1beta/files/test" => {
                        assert_eq!(request.method, "DELETE");
                        started.notify_one();
                        release.notified().await;
                        MockResponse::json(200, "{}")
                    }
                    path => panic!("unexpected {path}"),
                }
            }
            .boxed()
        });
        let gemini = client(&server, &unique_key("cleanup"));
        block_on(async {
            let result =
                tokio::time::timeout(Duration::from_secs(5), gemini.transcribe(&[0.1, -0.1], &[]))
                    .await
                    .expect("delivery must not wait for the deletion response");
            if fail_interaction {
                assert_eq!(
                    result,
                    Err(CloudError::Service {
                        status: 503,
                        message: "Unavailable".into()
                    })
                );
            } else {
                assert_eq!(result.unwrap(), "Ready.");
            }
            tokio::time::timeout(Duration::from_secs(5), deletion_started.notified())
                .await
                .expect("deletion requested");
            release_deletion.notify_one();
        });
    }

    #[test]
    fn finished_text_does_not_wait_for_deletion_response() {
        check_delivery(false);
    }

    #[test]
    fn failed_transcription_still_deletes_without_delaying_error() {
        check_delivery(true);
    }

    #[test]
    fn cancelled_transcription_still_deletes_the_upload() {
        let deleted = Arc::new(Notify::new());
        let notify = deleted.clone();
        let server = MockServer::start_async(move |request| {
            let notify = notify.clone();
            async move {
                let base = format!("http://{}", request.header("host").unwrap());
                if let Some(response) = files_api(&request, &base, "slow") {
                    return response;
                }
                match request.path_only() {
                    "/v1beta/interactions" if request.body_text().contains(r#""data":"#) => {
                        MockResponse::json(415, "{}")
                    }
                    "/v1beta/interactions" => {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        MockResponse::json(200, DONE)
                    }
                    _ => {
                        notify.notify_one();
                        MockResponse::json(200, "{}")
                    }
                }
            }
            .boxed()
        });
        let gemini = client(&server, &unique_key("cancelled"));
        block_on(async {
            let samples = speech();
            let transcription = gemini.transcribe(&samples, &[]);
            assert!(
                tokio::time::timeout(Duration::from_secs(2), transcription)
                    .await
                    .is_err()
            );
            tokio::time::timeout(Duration::from_secs(5), deleted.notified())
                .await
                .expect("deletion after cancel");
        });
    }

    fn mail_context() -> ContextSnapshot {
        ContextSnapshot {
            application_name: "Mail".into(),
            executable: Some("HxOutlook.exe".into()),
            window_title: Some("Re: Project update".into()),
            document_url: None,
            focused_role: Some("Edit".into()),
            text_before_cursor: "Hi Maya,".into(),
            selected_text: String::new(),
            text_after_cursor: "Best, Levi".into(),
            nearby_text: "Maya Example\nProject update".into(),
        }
    }

    #[test]
    fn vocabulary_combines_explicit_terms_and_bounded_context() {
        let context = mail_context();
        let terms = gemini_vocabulary("WhisprGo\nRØDE NT-USB+", Some(&context));
        assert_eq!(terms[..2], ["WhisprGo", "RØDE NT-USB+"]);
        assert!(terms.contains(&"Mail".to_string()));
        assert!(terms.contains(&"Maya".to_string()));
        assert!(terms.contains(&"Levi".to_string()));
        assert!(terms.contains(&"Re: Project update".to_string()));
        assert!(terms.contains(&"Best".to_string()));
        let unique: std::collections::HashSet<_> = terms.iter().collect();
        assert_eq!(unique.len(), terms.len());
        assert!(terms.len() <= 100);
        assert_eq!(context.focused_text_character_count(), 18);
        assert_eq!(context.text_character_count(), 45);
    }

    #[test]
    fn vocabulary_filters_tokens_and_folds_duplicates() {
        let context = ContextSnapshot {
            application_name: "Code".into(),
            nearby_text: "the quick fox, (iPhone) v2 x86_64 a@b.c re-run café Cafe \u{201c}Zürich\u{201d} zurich ab AB".into(),
            ..Default::default()
        };
        let terms = gemini_vocabulary(" ,; Café ;cafe;  é; ", Some(&context));
        assert_eq!(
            terms,
            [
                "Café", "Code", "iPhone", "x86_64", "a@b.c", "re-run", "Zürich"
            ]
        );
        // Profile terms alone, capped at 100.
        let profile: Vec<String> = (0..150).map(|index| format!("Term{index}")).collect();
        let capped = gemini_vocabulary(&profile.join(","), Some(&context));
        assert_eq!(capped.len(), 100);
        assert_eq!(capped[99], "Term99");
        let long = "x".repeat(101);
        assert!(gemini_vocabulary(&long, None).is_empty());
        assert_eq!(gemini_vocabulary("a\r\nOK", None), ["OK"]);
    }
}
