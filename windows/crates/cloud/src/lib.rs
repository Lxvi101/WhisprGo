//! Cloud transcription and cleanup clients for WhisprGo.
//!
//! API CONTRACT (the app codes against these signatures; keep them stable).
//! Every async function must be awaited inside the Tokio runtime from
//! `whisprgo_core::rt` (the app spawns them there). Every client is `Clone`
//! (cheap, `Arc` inside) and shares one pooled `reqwest::Client`.

pub mod chatgpt;
pub mod draft;
pub mod error;
pub mod gemini;
pub mod http;
pub mod instruct;
mod multipart;
pub mod openai;
pub mod upload;

#[cfg(test)]
mod test_support;

pub use chatgpt::{ChatGptAccount, ChatGptAuth, ChatGptTranscriber};
pub use draft::{DraftInput, Polished, ProCleanupDraft};
pub use error::CloudError;
pub use gemini::{GeminiTranscriber, gemini_vocabulary};
pub use instruct::InstructProClient;
pub use openai::OpenAiTranscriber;
pub use upload::{AudioUpload, UploadFormat};

/// The app moves clients across threads and spawns their futures on the
/// shared runtime, so everything public must be `Send + Sync` and every
/// future `Send`.
#[cfg(test)]
mod thread_safety {
    use super::*;

    fn shareable<T: Clone + Send + Sync + 'static>() {}
    fn sendable<T: Send>(_: &T) {}

    #[test]
    fn clients_are_shareable() {
        shareable::<OpenAiTranscriber>();
        shareable::<InstructProClient>();
        shareable::<GeminiTranscriber>();
        shareable::<ChatGptAuth>();
        shareable::<ChatGptTranscriber>();
        shareable::<ProCleanupDraft>();
        shareable::<CloudError>();
        shareable::<AudioUpload>();
    }

    #[allow(dead_code, clippy::let_underscore_future)]
    fn futures_are_send(
        openai: OpenAiTranscriber,
        instruct: InstructProClient,
        gemini: GeminiTranscriber,
        auth: ChatGptAuth,
        chatgpt: ChatGptTranscriber,
        draft: ProCleanupDraft,
    ) {
        sendable(&openai.transcribe(&[], "model"));
        sendable(&instruct.polish("text", None, ""));
        sendable(&gemini.transcribe(&[], &[]));
        sendable(&auth.sign_in());
        sendable(&auth.renew_if_needed_soon());
        sendable(&chatgpt.transcribe(&[]));
        let input = DraftInput {
            transcript: String::new(),
            context: None,
            profile_prompt: String::new(),
        };
        sendable(&draft.resolve(input, || instruct.polish("text", None, "")));
    }
}
