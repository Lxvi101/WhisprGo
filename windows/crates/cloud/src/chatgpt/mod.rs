//! ChatGPT Mode: WhisprGo's own ChatGPT sign-in (OAuth PKCE) and transcription
//! through the endpoint the ChatGPT apps use.

mod auth;
mod client;
mod credentials;
mod oauth;

pub use auth::{ChatGptAccount, ChatGptAuth};
pub use client::ChatGptTranscriber;
