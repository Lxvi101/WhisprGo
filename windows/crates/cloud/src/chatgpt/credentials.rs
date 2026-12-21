//! ChatGPT session storage (see ChatGPTCredentials.swift).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::CloudError;

pub(crate) const AUTH_CLAIM: &str = "https://api.openai.com/auth";
pub(crate) const PROFILE_CLAIM: &str = "https://api.openai.com/profile";

/// A ChatGPT sign-in owned by WhisprGo. It is independent of any Codex CLI
/// session, so renewing it never rotates a refresh token another app relies on.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Credentials {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(rename = "accountID")]
    pub account_id: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub plan_type: Option<String>,
    /// Expiry of `access_token` in Unix seconds, read from its JWT `exp` claim.
    #[serde(default)]
    pub expires_at: Option<f64>,
}

/// Tokens never appear in logs or panic messages.
impl std::fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("account_id", &self.account_id)
            .field("plan_type", &self.plan_type)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl Credentials {
    pub fn expires_within(&self, interval: Duration, now: SystemTime) -> bool {
        let Some(expires_at) = self.expires_at else {
            return false;
        };
        let now = now
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs_f64())
            .unwrap_or(0.0);
        expires_at - now < interval.as_secs_f64()
    }

    /// Builds credentials from an OAuth token response. A refresh response may
    /// omit the refresh or ID token, in which case the previous ones are kept.
    pub fn make(
        access_token: &str,
        refresh_token: Option<&str>,
        id_token: Option<&str>,
        previous: Option<&Credentials>,
    ) -> Option<Self> {
        let refresh_token =
            refresh_token.or(previous.map(|previous| previous.refresh_token.as_str()))?;
        if access_token.is_empty() || refresh_token.is_empty() {
            return None;
        }

        let id_token = id_token
            .map(str::to_string)
            .or_else(|| previous.and_then(|p| p.id_token.clone()));
        let access_claims = jwt_claims(access_token);
        let id_claims = id_token.as_deref().and_then(jwt_claims);
        let access_auth = access_claims
            .as_ref()
            .and_then(|claims| claims.get(AUTH_CLAIM))
            .and_then(Value::as_object);
        let id_auth = id_claims
            .as_ref()
            .and_then(|claims| claims.get(AUTH_CLAIM))
            .and_then(Value::as_object);
        let string = |object: Option<&Map<String, Value>>, key: &str| {
            object
                .and_then(|object| object.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };

        let account_id = string(id_auth, "chatgpt_account_id")
            .or_else(|| string(access_auth, "chatgpt_account_id"))
            .or_else(|| previous.map(|previous| previous.account_id.clone()))
            .filter(|account| !account.is_empty())?;

        let profile = access_claims
            .as_ref()
            .and_then(|claims| claims.get(PROFILE_CLAIM))
            .and_then(Value::as_object);
        let email = string(id_claims.as_ref(), "email")
            .or_else(|| string(profile, "email"))
            .or_else(|| previous.and_then(|previous| previous.email.clone()));
        let plan_type = string(access_auth, "chatgpt_plan_type")
            .or_else(|| string(id_auth, "chatgpt_plan_type"))
            .or_else(|| previous.and_then(|previous| previous.plan_type.clone()));
        let expires_at = access_claims
            .as_ref()
            .and_then(|claims| claims.get("exp"))
            .and_then(Value::as_f64);

        Some(Self {
            access_token: access_token.to_string(),
            refresh_token: refresh_token.to_string(),
            id_token,
            account_id,
            email,
            plan_type,
            expires_at,
        })
    }
}

/// Decodes a JWT payload without verifying it. The token is only used to
/// read display data and expiry; the server remains the authority.
pub(crate) fn jwt_claims(token: &str) -> Option<Map<String, Value>> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let normalized: String = parts[1]
        .chars()
        .filter(|character| *character != '=')
        .map(|character| match character {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(true),
    );
    let bytes = engine.decode(normalized).ok()?;
    match serde_json::from_slice(&bytes).ok()? {
        Value::Object(claims) => Some(claims),
        _ => None,
    }
}

/// The ChatGPT failure cases of the Mac app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChatGptError {
    SignInRequired,
    SessionExpired,
    SignInFailed(String),
    CallbackPortInUse,
    Service(u16),
    Unreachable,
    InvalidResponse,
    Cancelled,
}

impl From<ChatGptError> for CloudError {
    fn from(error: ChatGptError) -> Self {
        match error {
            ChatGptError::SignInRequired => CloudError::SignInRequired,
            ChatGptError::SessionExpired => CloudError::SessionExpired,
            ChatGptError::SignInFailed(reason) => CloudError::SignInFailed(reason),
            ChatGptError::CallbackPortInUse => CloudError::CallbackPortInUse,
            ChatGptError::Service(status) => CloudError::Service {
                status,
                message: service_message(status),
            },
            ChatGptError::Unreachable => CloudError::Unreachable,
            ChatGptError::InvalidResponse => CloudError::InvalidResponse,
            ChatGptError::Cancelled => CloudError::Cancelled,
        }
    }
}

pub(crate) fn service_message(status: u16) -> String {
    match status {
        401 => "ChatGPT rejected the sign-in. Sign in again in Settings.".into(),
        403 => "ChatGPT denied this dictation request for your account.".into(),
        413 => "This recording is too large for ChatGPT.".into(),
        429 => "ChatGPT reached its dictation limit. Try again shortly.".into(),
        500.. => {
            format!(
                "ChatGPT could not transcribe right now (HTTP {status}). The recording is in History for Retry."
            )
        }
        _ => format!("ChatGPT could not transcribe this recording (HTTP {status})."),
    }
}

/// Where the session lives between launches.
pub(crate) trait CredentialStore: Send + Sync {
    fn load(&self) -> Option<Credentials>;
    fn save(&self, credentials: &Credentials) -> Result<(), String>;
    fn delete(&self) -> Result<(), String>;
}

/// One DPAPI-protected secret (`secrets::name::CHATGPT_SESSION`) holding the
/// session as JSON. Tokens leave it only in memory, for requests to OpenAI.
pub(crate) struct SecretsStore;

impl CredentialStore for SecretsStore {
    fn load(&self) -> Option<Credentials> {
        let bytes = whisprgo_core::secrets::load(whisprgo_core::secrets::name::CHATGPT_SESSION)?;
        serde_json::from_slice(&bytes)
            .inspect_err(|error| log::warn!("The stored ChatGPT session is unreadable: {error}"))
            .ok()
    }

    fn save(&self, credentials: &Credentials) -> Result<(), String> {
        let json = serde_json::to_vec(credentials).map_err(|error| error.to_string())?;
        whisprgo_core::secrets::save(whisprgo_core::secrets::name::CHATGPT_SESSION, &json)
            .map_err(|error| format!("{error:#}"))
    }

    fn delete(&self) -> Result<(), String> {
        whisprgo_core::secrets::delete(whisprgo_core::secrets::name::CHATGPT_SESSION)
            .map_err(|error| format!("{error:#}"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use parking_lot::Mutex;
    use serde_json::json;

    use super::{
        AUTH_CLAIM, ChatGptError, CredentialStore, Credentials, PROFILE_CLAIM, jwt_claims,
        service_message,
    };
    use crate::CloudError;
    use crate::chatgpt::ChatGptAccount;
    use crate::test_support::jwt;

    #[derive(Default)]
    pub(crate) struct MemoryStore {
        pub value: Mutex<Option<Credentials>>,
        pub saved: Mutex<Option<Credentials>>,
        pub deleted: Mutex<bool>,
    }

    impl MemoryStore {
        pub fn with(value: Option<Credentials>) -> Self {
            Self {
                value: Mutex::new(value),
                ..Default::default()
            }
        }
    }

    impl CredentialStore for std::sync::Arc<MemoryStore> {
        fn load(&self) -> Option<Credentials> {
            self.value.lock().clone()
        }
        fn save(&self, credentials: &Credentials) -> Result<(), String> {
            *self.value.lock() = Some(credentials.clone());
            *self.saved.lock() = Some(credentials.clone());
            Ok(())
        }
        fn delete(&self) -> Result<(), String> {
            *self.value.lock() = None;
            *self.deleted.lock() = true;
            Ok(())
        }
    }

    #[test]
    fn credentials_read_account_email_plan_and_expiry_from_tokens() {
        let expiry = 2_000_000_000.0;
        let access = jwt(json!({
            "exp": expiry,
            AUTH_CLAIM: {"chatgpt_account_id": "acct-access", "chatgpt_plan_type": "plus"},
        }));
        let id = jwt(
            json!({"email": "user@example.com", AUTH_CLAIM: {"chatgpt_account_id": "acct-id"}}),
        );

        let credentials = Credentials::make(&access, Some("refresh"), Some(&id), None).unwrap();
        assert_eq!(credentials.account_id, "acct-id");
        assert_eq!(credentials.email.as_deref(), Some("user@example.com"));
        assert_eq!(credentials.plan_type.as_deref(), Some("plus"));
        assert_eq!(credentials.expires_at, Some(expiry));
        let account = ChatGptAccount {
            email: credentials.email.clone(),
            plan_type: credentials.plan_type.clone(),
        };
        assert_eq!(account.plan_title().as_deref(), Some("Plus"));
        let at = |offset: f64| UNIX_EPOCH + Duration::from_secs_f64(expiry + offset);
        assert!(credentials.expires_within(Duration::from_secs(60), at(-30.0)));
        assert!(!credentials.expires_within(Duration::from_secs(60), at(-600.0)));
        assert!(
            !format!("{credentials:?}").contains(&access),
            "Debug never prints tokens"
        );
    }

    #[test]
    fn email_falls_back_to_the_profile_claim_and_integer_expiry_is_read() {
        let access = jwt(json!({
            "exp": 1_900_000_000_u64,
            AUTH_CLAIM: {"chatgpt_account_id": "acct"},
            PROFILE_CLAIM: {"email": "profile@example.com"},
        }));
        let credentials = Credentials::make(&access, Some("r"), None, None).unwrap();
        assert_eq!(credentials.email.as_deref(), Some("profile@example.com"));
        assert_eq!(credentials.expires_at, Some(1_900_000_000.0));
        assert_eq!(credentials.plan_type, None);
    }

    #[test]
    fn refresh_response_keeps_previous_refresh_token_when_not_rotated() {
        let previous = Credentials::make(
            &jwt(json!({AUTH_CLAIM: {"chatgpt_account_id": "acct"}})),
            Some("original"),
            Some(&jwt(json!({"email": "a@b.c"}))),
            None,
        )
        .unwrap();
        let renewed =
            Credentials::make(&jwt(json!({"exp": 1.0})), None, None, Some(&previous)).unwrap();
        assert_eq!(renewed.refresh_token, "original");
        assert_eq!(renewed.account_id, "acct");
        assert_eq!(renewed.email.as_deref(), Some("a@b.c"));
        assert_eq!(renewed.id_token, previous.id_token);
    }

    #[test]
    fn credentials_without_an_account_are_rejected() {
        assert!(Credentials::make(&jwt(json!({})), Some("r"), None, None).is_none());
        assert!(Credentials::make("not-a-jwt", Some("r"), None, None).is_none());
        let access = jwt(json!({AUTH_CLAIM: {"chatgpt_account_id": "acct"}}));
        assert!(Credentials::make(&access, None, None, None).is_none());
        assert!(Credentials::make(&access, Some(""), None, None).is_none());
        assert!(Credentials::make("", Some("r"), None, None).is_none());
    }

    #[test]
    fn jwt_payloads_decode_with_or_without_padding() {
        assert!(jwt_claims("a.b").is_none());
        assert!(jwt_claims("a.!!!.c").is_none());
        // `{"a":1}` is eyJhIjoxfQ== and `{"ab":1}` is eyJhYiI6MX0=; JWTs drop the padding.
        assert_eq!(jwt_claims("h.eyJhIjoxfQ.s").unwrap()["a"], 1);
        assert_eq!(jwt_claims("h.eyJhYiI6MX0=.s").unwrap()["ab"], 1);
        assert_eq!(jwt_claims("h.eyJhYiI6MX0.s").unwrap()["ab"], 1);
        assert!(jwt_claims("h.WzFd.s").is_none(), "arrays are not claims");
    }

    #[test]
    fn stored_session_round_trips_as_json() {
        let credentials = Credentials::make(
            &jwt(json!({"exp": 5.0, AUTH_CLAIM: {"chatgpt_account_id": "acct"}})),
            Some("r"),
            None,
            None,
        )
        .unwrap();
        let json = serde_json::to_value(&credentials).unwrap();
        assert_eq!(json["accountID"], "acct");
        assert_eq!(json["refreshToken"], "r");
        assert_eq!(
            serde_json::from_value::<Credentials>(json).unwrap(),
            credentials
        );
    }

    #[test]
    fn service_errors_have_the_mac_messages() {
        assert!(service_message(429).contains("limit"));
        assert_eq!(
            service_message(401),
            "ChatGPT rejected the sign-in. Sign in again in Settings."
        );
        assert_eq!(
            service_message(413),
            "This recording is too large for ChatGPT."
        );
        assert_eq!(
            service_message(503),
            "ChatGPT could not transcribe right now (HTTP 503). The recording is in History for Retry."
        );
        assert_eq!(
            service_message(404),
            "ChatGPT could not transcribe this recording (HTTP 404)."
        );
        assert_eq!(
            CloudError::from(ChatGptError::Service(403)),
            CloudError::Service {
                status: 403,
                message: "ChatGPT denied this dictation request for your account.".into()
            }
        );
        assert_eq!(
            CloudError::from(ChatGptError::SignInFailed("Nope.".into())).to_string(),
            "ChatGPT sign-in did not finish. Nope."
        );
    }
}
