//! WhisprGo's ChatGPT session: DPAPI persistence, an in-memory copy for the
//! latency-sensitive path, and single-flight token renewal.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use super::credentials::{ChatGptError, CredentialStore, Credentials, SecretsStore};
use super::oauth::{self, OAuthConfig, Opener};
use crate::CloudError;

/// Renew when the access token has less than this much life left, so a
/// dictation never waits on an expiry that happens mid-request.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
/// How long a new sign-in waits for an older one to release port 1455.
const SIGN_IN_HANDOVER: Duration = Duration::from_secs(3);

/// The signed-in account shown in Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatGptAccount {
    pub email: Option<String>,
    pub plan_type: Option<String>,
}

impl ChatGptAccount {
    /// The plan as shown in Settings, such as "Plus" or "Pro Lite".
    pub fn plan_title(&self) -> Option<String> {
        let plan = self.plan_type.as_deref().filter(|plan| !plan.is_empty())?;
        let title = match plan.to_lowercase().as_str() {
            "plus" => "Plus",
            "pro" => "Pro",
            "prolite" | "pro_lite" => "Pro Lite",
            "team" => "Team",
            "business" => "Business",
            "enterprise" => "Enterprise",
            "edu" => "Edu",
            "free" => "Free",
            _ => return Some(capitalized(plan)),
        };
        Some(title.to_string())
    }
}

fn capitalized(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut word_start = true;
    for character in text.chars() {
        if character.is_whitespace() {
            word_start = true;
            result.push(character);
        } else if word_start {
            word_start = false;
            result.extend(character.to_uppercase());
        } else {
            result.extend(character.to_lowercase());
        }
    }
    result
}

fn account_of(credentials: &Credentials) -> ChatGptAccount {
    ChatGptAccount {
        email: credentials.email.clone(),
        plan_type: credentials.plan_type.clone(),
    }
}

/// The ChatGPT session: stored DPAPI-protected (`secrets::name::CHATGPT_SESSION`),
/// kept in memory, renewed five minutes before expiry with a single shared
/// request. Independent of any Codex CLI sign-in (`~/.codex` is never read).
///
/// [`ChatGptAuth::new`] returns a handle to the one process-wide session, so
/// two parts of the app can never rotate the refresh token behind each
/// other's back.
#[derive(Clone)]
pub struct ChatGptAuth {
    inner: Arc<Inner>,
}

struct Inner {
    store: Box<dyn CredentialStore>,
    config: OAuthConfig,
    opener: Opener,
    state: Mutex<State>,
    sign_in_cancel: Mutex<Option<Arc<Notify>>>,
    /// Held by the running sign-in, which owns the callback port.
    sign_in_slot: tokio::sync::Mutex<()>,
}

struct State {
    credentials: Option<Credentials>,
    refresh: Option<Refresh>,
}

type RefreshResult = Result<Credentials, ChatGptError>;

struct Refresh {
    id: u64,
    result: Shared<BoxFuture<'static, RefreshResult>>,
    abort: AbortHandle,
}

static SHARED: LazyLock<ChatGptAuth> = LazyLock::new(|| {
    ChatGptAuth::with_parts(
        Box::new(SecretsStore),
        OAuthConfig::production(),
        Arc::new(oauth::open_browser),
    )
});
static NEXT_REFRESH_ID: AtomicU64 = AtomicU64::new(1);

impl ChatGptAuth {
    /// Loads a stored session, if any.
    pub fn new() -> Self {
        SHARED.clone()
    }

    pub(crate) fn with_parts(
        store: Box<dyn CredentialStore>,
        config: OAuthConfig,
        opener: Opener,
    ) -> Self {
        let credentials = store.load();
        Self {
            inner: Arc::new(Inner {
                store,
                config,
                opener,
                state: Mutex::new(State {
                    credentials,
                    refresh: None,
                }),
                sign_in_cancel: Mutex::new(None),
                sign_in_slot: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub fn account(&self) -> Option<ChatGptAccount> {
        self.inner.state.lock().credentials.as_ref().map(account_of)
    }

    /// Opens the browser for sign-in and waits for the localhost:1455
    /// callback. Cancellable by dropping the future or calling [`Self::cancel_sign_in`].
    /// Starting a new sign-in cancels one that is still waiting.
    pub async fn sign_in(&self) -> Result<ChatGptAccount, CloudError> {
        let cancel = Arc::new(Notify::new());
        if let Some(previous) = self.inner.sign_in_cancel.lock().replace(cancel.clone()) {
            previous.notify_one();
        }
        let _registration = CancelRegistration {
            inner: &self.inner,
            cancel: cancel.clone(),
        };
        let _slot = tokio::time::timeout(SIGN_IN_HANDOVER, self.inner.sign_in_slot.lock())
            .await
            .map_err(|_| CloudError::CallbackPortInUse)?;

        let credentials = oauth::sign_in(
            &self.inner.config,
            self.inner.opener.clone(),
            cancel.notified(),
        )
        .await?;

        let mut state = self.inner.state.lock();
        if let Err(error) = self.inner.store.save(&credentials) {
            log::error!("Could not save the ChatGPT sign-in: {error}");
            return Err(CloudError::SignInFailed(
                "Windows could not save the sign-in.".into(),
            ));
        }
        if let Some(refresh) = state.refresh.take() {
            refresh.abort.abort();
        }
        let account = account_of(&credentials);
        state.credentials = Some(credentials);
        Ok(account)
    }

    pub fn cancel_sign_in(&self) {
        if let Some(cancel) = self.inner.sign_in_cancel.lock().take() {
            cancel.notify_one();
        }
    }

    pub fn sign_out(&self) {
        let mut state = self.inner.state.lock();
        if let Some(refresh) = state.refresh.take() {
            refresh.abort.abort();
        }
        state.credentials = None;
        if let Err(error) = self.inner.store.delete() {
            log::warn!("Could not delete the stored ChatGPT session: {error}");
        }
    }

    /// Renews the access token now if it expires within a few minutes.
    /// Called when recording starts, so the request after release never
    /// waits. The renewal continues even if this future is dropped.
    pub async fn renew_if_needed_soon(&self) {
        let Some(current) = self.current() else {
            return;
        };
        if current.expires_within(REFRESH_MARGIN, SystemTime::now())
            && let Err(error) = self.renew(current).await
        {
            log::info!("ChatGPT token renewal failed: {error:?}");
        }
    }

    fn current(&self) -> Option<Credentials> {
        self.inner.state.lock().credentials.clone()
    }

    /// Credentials whose access token is good for at least five minutes.
    pub(crate) async fn valid_credentials(&self) -> Result<Credentials, ChatGptError> {
        let current = self.current().ok_or(ChatGptError::SignInRequired)?;
        if !current.expires_within(REFRESH_MARGIN, SystemTime::now()) {
            return Ok(current);
        }
        self.renew(current).await
    }

    /// Renews after the server rejected `rejected_token`. Concurrent callers
    /// share one renewal, and a token already replaced is not renewed again.
    pub(crate) async fn credentials_after_rejecting(
        &self,
        rejected_token: &str,
    ) -> Result<Credentials, ChatGptError> {
        let current = self.current().ok_or(ChatGptError::SignInRequired)?;
        if current.access_token != rejected_token {
            return Ok(current);
        }
        self.renew(current).await
    }

    /// Joins the renewal in flight or starts one on the shared runtime. The
    /// result is applied by the renewal task itself, so it completes even if
    /// every caller stops waiting.
    async fn renew(&self, stale: Credentials) -> RefreshResult {
        let result = {
            let mut state = self.inner.state.lock();
            match &state.refresh {
                Some(refresh) => refresh.result.clone(),
                None => {
                    let id = NEXT_REFRESH_ID.fetch_add(1, Ordering::Relaxed);
                    let inner = self.inner.clone();
                    let task = whisprgo_core::rt::spawn(async move {
                        let result = oauth::refresh(&inner.config, &stale).await;
                        inner.finish_refresh(id, &stale, result)
                    });
                    let abort = task.abort_handle();
                    let result = async move { task.await.unwrap_or(Err(ChatGptError::Cancelled)) }
                        .boxed()
                        .shared();
                    state.refresh = Some(Refresh {
                        id,
                        result: result.clone(),
                        abort,
                    });
                    result
                }
            }
        };
        match result.await {
            // A sign-out or a new sign-in replaced the session meanwhile.
            Err(ChatGptError::Cancelled) => self.current().ok_or(ChatGptError::SignInRequired),
            other => other,
        }
    }
}

impl Inner {
    fn finish_refresh(&self, id: u64, stale: &Credentials, result: RefreshResult) -> RefreshResult {
        let mut state = self.state.lock();
        if state
            .refresh
            .as_ref()
            .is_some_and(|refresh| refresh.id == id)
        {
            state.refresh = None;
        }
        // A sign-out or new sign-in during renewal wins.
        let same_session = state
            .credentials
            .as_ref()
            .is_some_and(|current| current.refresh_token == stale.refresh_token);
        match result {
            Ok(renewed) => {
                if !same_session {
                    return state
                        .credentials
                        .clone()
                        .ok_or(ChatGptError::SignInRequired);
                }
                if let Err(error) = self.store.save(&renewed) {
                    log::warn!("Could not save the renewed ChatGPT session: {error}");
                }
                state.credentials = Some(renewed.clone());
                Ok(renewed)
            }
            Err(ChatGptError::SessionExpired) => {
                if same_session {
                    state.credentials = None;
                    if let Err(error) = self.store.delete() {
                        log::warn!("Could not delete the expired ChatGPT session: {error}");
                    }
                }
                Err(ChatGptError::SessionExpired)
            }
            Err(error) => Err(error),
        }
    }
}

impl Default for ChatGptAuth {
    fn default() -> Self {
        Self::new()
    }
}

/// Unregisters a sign-in's cancel signal when it ends.
struct CancelRegistration<'a> {
    inner: &'a Inner,
    cancel: Arc<Notify>,
}

impl Drop for CancelRegistration<'_> {
    fn drop(&mut self) {
        let mut registered = self.inner.sign_in_cancel.lock();
        if registered
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.cancel))
        {
            *registered = None;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use parking_lot::Mutex;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    use super::super::credentials::tests::MemoryStore;
    use super::super::credentials::{AUTH_CLAIM, ChatGptError, Credentials};
    use super::super::oauth::{OAuthConfig, Opener, base64_url, parse_target};
    use super::{ChatGptAccount, ChatGptAuth};
    use crate::CloudError;
    use crate::test_support::{MockResponse, MockServer, block_on, jwt};

    fn now() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    pub(crate) fn credentials(expires_in: f64) -> Credentials {
        Credentials::make(
            &jwt(json!({"exp": now() + expires_in, AUTH_CLAIM: {"chatgpt_account_id": "acct"}})),
            Some("refresh"),
            None,
            None,
        )
        .unwrap()
    }

    pub(crate) fn config(server: &MockServer) -> OAuthConfig {
        OAuthConfig {
            issuer: server.base.clone(),
            port: 0,
            sign_in_timeout: Duration::from_secs(10),
        }
    }

    fn no_browser() -> Opener {
        Arc::new(|_: &str| -> Result<(), String> { Err("no browser in tests".into()) })
    }

    pub(crate) fn auth(store: &Arc<MemoryStore>, server: &MockServer) -> ChatGptAuth {
        ChatGptAuth::with_parts(Box::new(store.clone()), config(server), no_browser())
    }

    fn rotated_token_response() -> MockResponse {
        MockResponse::json(
            200,
            &json!({
                "access_token": jwt(json!({"exp": now() + 3_600.0, AUTH_CLAIM: {"chatgpt_account_id": "acct"}})),
                "refresh_token": "rotated",
            })
            .to_string(),
        )
    }

    #[test]
    fn concurrent_renewals_share_one_refresh_request() {
        let server = MockServer::start_async(|request| {
            Box::pin(async move {
                assert_eq!(request.path, "/oauth/token");
                tokio::time::sleep(Duration::from_millis(50)).await;
                rotated_token_response()
            })
        });
        let store = Arc::new(MemoryStore::with(Some(credentials(30.0))));
        let auth = auth(&store, &server);
        let (first, second) =
            block_on(async { futures::join!(auth.valid_credentials(), auth.valid_credentials()) });

        assert_eq!(server.calls().len(), 1);
        assert_eq!(first.unwrap().refresh_token, "rotated");
        assert_eq!(second.unwrap().refresh_token, "rotated");
        assert_eq!(
            store.saved.lock().as_ref().unwrap().refresh_token,
            "rotated"
        );

        let request = &server.calls()[0];
        assert!(
            request
                .header("content-type")
                .unwrap()
                .starts_with("application/json")
        );
        assert_eq!(
            request.json(),
            json!({"client_id": "app_EMoamEEZ73f0CkXaXp7hrann", "grant_type": "refresh_token",
                   "refresh_token": "refresh", "scope": "openid profile email"})
        );
    }

    #[test]
    fn fresh_tokens_are_not_renewed() {
        let server = MockServer::start(|_| panic!("no request expected"));
        let store = Arc::new(MemoryStore::with(Some(credentials(86_400.0))));
        let auth = auth(&store, &server);
        block_on(auth.renew_if_needed_soon());
        assert_eq!(
            block_on(auth.valid_credentials()).unwrap().refresh_token,
            "refresh"
        );
        assert!(server.calls().is_empty());
    }

    #[test]
    fn renew_if_needed_soon_renews_an_expiring_token() {
        let server = MockServer::start(|_| rotated_token_response());
        let store = Arc::new(MemoryStore::with(Some(credentials(60.0))));
        let auth = auth(&store, &server);
        block_on(auth.renew_if_needed_soon());
        assert_eq!(server.calls().len(), 1);
        // Already renewed: the next dictation does not wait.
        assert_eq!(
            block_on(auth.valid_credentials()).unwrap().refresh_token,
            "rotated"
        );
        assert_eq!(server.calls().len(), 1);
    }

    #[test]
    fn rejected_refresh_signs_out() {
        let server =
            MockServer::start(|_| MockResponse::json(401, r#"{"error":"refresh_token_reused"}"#));
        let store = Arc::new(MemoryStore::with(Some(credentials(30.0))));
        let auth = auth(&store, &server);
        assert_eq!(
            block_on(auth.valid_credentials()).err(),
            Some(ChatGptError::SessionExpired)
        );
        assert!(*store.deleted.lock());
        assert_eq!(auth.account(), None);
        assert_eq!(
            block_on(auth.valid_credentials()).err(),
            Some(ChatGptError::SignInRequired)
        );
    }

    #[test]
    fn transient_refresh_failure_keeps_the_session() {
        let server = MockServer::start(|_| MockResponse::status(503));
        let store = Arc::new(MemoryStore::with(Some(credentials(30.0))));
        let auth = auth(&store, &server);
        assert_eq!(
            block_on(auth.valid_credentials()).err(),
            Some(ChatGptError::Service(503))
        );
        assert!(auth.account().is_some());
        assert!(!*store.deleted.lock());
    }

    #[test]
    fn sign_out_during_renewal_wins() {
        let server = MockServer::start_async(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                rotated_token_response()
            })
        });
        let store = Arc::new(MemoryStore::with(Some(credentials(30.0))));
        let auth = auth(&store, &server);
        let result = block_on(async {
            let renewal = auth.valid_credentials();
            let sign_out = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                auth.sign_out();
            };
            futures::join!(renewal, sign_out).0
        });
        assert_eq!(result.err(), Some(ChatGptError::SignInRequired));
        assert_eq!(auth.account(), None);
        assert!(*store.deleted.lock());
        assert!(store.value.lock().is_none());
    }

    #[test]
    fn account_and_plan_titles() {
        let store = Arc::new(MemoryStore::with(None));
        let server = MockServer::start(|_| MockResponse::status(500));
        assert_eq!(auth(&store, &server).account(), None);
        let account = |plan: &str| {
            ChatGptAccount {
                email: None,
                plan_type: Some(plan.into()),
            }
            .plan_title()
        };
        assert_eq!(account("pro_lite").as_deref(), Some("Pro Lite"));
        assert_eq!(account("ENTERPRISE").as_deref(), Some("Enterprise"));
        assert_eq!(account("go plan").as_deref(), Some("Go Plan"));
        assert_eq!(account(""), None);
    }

    /// A browser that follows the authorize URL straight to the redirect.
    fn browser(
        extra: &'static str,
        page: Arc<Mutex<Option<String>>>,
        overrides_state: Option<&'static str>,
    ) -> Opener {
        Arc::new(move |url: &str| {
            let (path, parameters) = parse_target(&url[url.find("/oauth").unwrap()..]);
            assert_eq!(path, "/oauth/authorize");
            let state = overrides_state
                .map(str::to_string)
                .unwrap_or_else(|| parameters["state"].clone());
            let redirect = parameters["redirect_uri"].replace("localhost", "127.0.0.1");
            let challenge = parameters["code_challenge"].clone();
            let target = format!("{redirect}?state={state}{extra}&code_challenge_seen={challenge}");
            let page = page.clone();
            whisprgo_core::rt::spawn(async move {
                let response = reqwest::get(target).await.unwrap();
                *page.lock() = Some(response.text().await.unwrap());
            });
            Ok(())
        })
    }

    fn token_server(challenge: Arc<Mutex<Option<String>>>) -> MockServer {
        MockServer::start(move |request| {
            assert_eq!(request.path, "/oauth/token");
            assert_eq!(
                request.header("content-type"),
                Some("application/x-www-form-urlencoded")
            );
            let (_, form) = parse_target(&format!("/?{}", request.body_text()));
            assert_eq!(form["grant_type"], "authorization_code");
            assert_eq!(form["code"], "the-code");
            assert_eq!(form["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
            assert!(form["redirect_uri"].starts_with("http://localhost:"));
            *challenge.lock() = Some(base64_url(&Sha256::digest(
                form["code_verifier"].as_bytes(),
            )));
            MockResponse::json(
                200,
                &json!({
                    "access_token": jwt(json!({"exp": 4_000_000_000_u64,
                        AUTH_CLAIM: {"chatgpt_account_id": "acct", "chatgpt_plan_type": "pro"}})),
                    "refresh_token": "fresh-refresh",
                    "id_token": jwt(json!({"email": "user@example.com"})),
                })
                .to_string(),
            )
        })
    }

    fn sign_in_with(
        extra: &'static str,
        state: Option<&'static str>,
    ) -> (
        Result<ChatGptAccount, CloudError>,
        Arc<MemoryStore>,
        Option<String>,
        MockServer,
    ) {
        let challenge = Arc::new(Mutex::new(None));
        let server = token_server(challenge.clone());
        let page = Arc::new(Mutex::new(None));
        let store = Arc::new(MemoryStore::with(None));
        let auth = ChatGptAuth::with_parts(
            Box::new(store.clone()),
            config(&server),
            browser(extra, page.clone(), state),
        );
        let result = block_on(async {
            let result = auth.sign_in().await;
            for _ in 0..100 {
                if page.lock().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            result
        });
        let page = page.lock().clone();
        if result.is_ok() {
            assert_eq!(auth.account(), result.clone().ok());
        }
        (result, store, page, server)
    }

    #[test]
    fn sign_in_exchanges_the_code_with_pkce_and_stores_the_session() {
        let (result, store, page, server) = sign_in_with("&code=the-code", None);
        assert_eq!(
            result.unwrap(),
            ChatGptAccount {
                email: Some("user@example.com".into()),
                plan_type: Some("pro".into())
            }
        );
        assert_eq!(
            store.saved.lock().as_ref().unwrap().refresh_token,
            "fresh-refresh"
        );
        assert!(page.unwrap().contains("Signed in to WhisprGo"));
        assert_eq!(server.calls().len(), 1);
    }

    #[test]
    fn sign_in_verifier_matches_the_challenge_sent_to_the_browser() {
        let challenge = Arc::new(Mutex::new(None));
        let server = token_server(challenge.clone());
        let page = Arc::new(Mutex::new(None));
        let seen = Arc::new(Mutex::new(None::<String>));
        let recorded = seen.clone();
        let inner = browser("&code=the-code", page, None);
        let opener: Opener = Arc::new(move |url: &str| {
            let (_, parameters) = parse_target(&url[url.find("/oauth").unwrap()..]);
            *recorded.lock() = Some(parameters["code_challenge"].clone());
            inner(url)
        });
        let store = Arc::new(MemoryStore::with(None));
        let auth = ChatGptAuth::with_parts(Box::new(store), config(&server), opener);
        block_on(auth.sign_in()).unwrap();
        assert_eq!(*challenge.lock(), *seen.lock());
        assert!(seen.lock().is_some());
    }

    #[test]
    fn sign_in_rejects_a_foreign_state() {
        let (result, store, page, server) = sign_in_with("&code=the-code", Some("forged"));
        assert_eq!(
            result,
            Err(CloudError::SignInFailed(
                "The browser returned an unexpected sign-in.".into()
            ))
        );
        assert!(
            page.unwrap()
                .contains("This sign-in link was not started by WhisprGo.")
        );
        assert!(store.saved.lock().is_none());
        assert!(server.calls().is_empty());
    }

    #[test]
    fn sign_in_reports_the_authorization_error() {
        let (result, _, page, _) =
            sign_in_with("&error=access_denied&error_description=You+said+no.", None);
        assert_eq!(result, Err(CloudError::SignInFailed("You said no.".into())));
        assert!(page.unwrap().contains("You said no."));
        let (result, _, _, _) = sign_in_with("&error=access_denied", None);
        assert_eq!(
            result,
            Err(CloudError::SignInFailed("access_denied".into()))
        );
        let (result, _, page, _) = sign_in_with("", None);
        assert_eq!(
            result,
            Err(CloudError::SignInFailed(
                "No authorization code was returned.".into()
            ))
        );
        assert!(
            page.unwrap()
                .contains("No authorization code was returned.")
        );
    }

    #[test]
    fn sign_in_fails_when_the_port_is_taken_or_the_browser_cannot_open() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = MockServer::start(|_| MockResponse::status(500));
        let store = Arc::new(MemoryStore::with(None));
        let config = OAuthConfig {
            port: taken.local_addr().unwrap().port(),
            ..config(&server)
        };
        let auth = ChatGptAuth::with_parts(Box::new(store.clone()), config, no_browser());
        assert_eq!(block_on(auth.sign_in()), Err(CloudError::CallbackPortInUse));
        drop(taken);
        let config = OAuthConfig {
            port: 0,
            ..auth.inner.config.clone()
        };
        let auth = ChatGptAuth::with_parts(Box::new(store), config, no_browser());
        assert_eq!(
            block_on(auth.sign_in()),
            Err(CloudError::SignInFailed(
                "The browser could not be opened.".into()
            ))
        );
    }

    fn waiting_auth(timeout: Duration) -> (ChatGptAuth, MockServer) {
        let server = MockServer::start(|_| MockResponse::status(500));
        let store = Arc::new(MemoryStore::with(None));
        let config = OAuthConfig {
            sign_in_timeout: timeout,
            ..config(&server)
        };
        let opener: Opener = Arc::new(|_: &str| -> Result<(), String> { Ok(()) });
        (
            ChatGptAuth::with_parts(Box::new(store), config, opener),
            server,
        )
    }

    #[test]
    fn sign_in_can_be_cancelled_and_restarted() {
        let (auth, _server) = waiting_auth(Duration::from_secs(30));
        block_on(async {
            let waiting = tokio::spawn({
                let auth = auth.clone();
                async move { auth.sign_in().await }
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            auth.cancel_sign_in();
            let result = tokio::time::timeout(Duration::from_secs(2), waiting)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result, Err(CloudError::Cancelled));

            // A second sign-in cancels the first one that is still waiting.
            let first = tokio::spawn({
                let auth = auth.clone();
                async move { auth.sign_in().await }
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            let second = tokio::spawn({
                let auth = auth.clone();
                async move { auth.sign_in().await }
            });
            let first = tokio::time::timeout(Duration::from_secs(2), first)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first, Err(CloudError::Cancelled));
            tokio::time::sleep(Duration::from_millis(100)).await;
            auth.cancel_sign_in();
            let second = tokio::time::timeout(Duration::from_secs(2), second)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(second, Err(CloudError::Cancelled));
        });
    }

    #[test]
    fn sign_in_times_out() {
        let (auth, _server) = waiting_auth(Duration::from_millis(200));
        assert_eq!(
            block_on(auth.sign_in()),
            Err(CloudError::SignInFailed(
                "The browser sign-in timed out.".into()
            ))
        );
    }
}
