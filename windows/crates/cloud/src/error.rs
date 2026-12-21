#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CloudError {
    #[error("{0} needs an API key. Add it in Settings → Accounts.")]
    MissingApiKey(&'static str),
    #[error("Sign in with ChatGPT in Settings to use ChatGPT Mode.")]
    SignInRequired,
    #[error("Your ChatGPT sign-in expired. Sign in again in Settings.")]
    SessionExpired,
    #[error("ChatGPT sign-in did not finish. {0}")]
    SignInFailed(String),
    #[error(
        "Another sign-in is already waiting on this PC (port 1455). Finish or close it, then try again."
    )]
    CallbackPortInUse,
    /// An HTTP error with a user-facing message (already mapped from status/body).
    #[error("{message}")]
    Service { status: u16, message: String },
    #[error("The service could not be reached. Check your internet connection.")]
    Unreachable,
    #[error("The service returned an invalid response.")]
    InvalidResponse,
    #[error("The recording is too large to upload.")]
    TooLarge,
    #[error("Cancelled")]
    Cancelled,
}
