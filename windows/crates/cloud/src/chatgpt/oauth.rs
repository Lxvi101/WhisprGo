//! OAuth PKCE sign-in flow (see ChatGPTOAuth.swift).
//!
//! The ChatGPT browser sign-in: OAuth 2.0 authorization code with PKCE and a
//! loopback redirect. This is the same public-client flow the Codex CLI uses,
//! so its client ID and registered redirect URI are reused.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use super::credentials::{ChatGptError, Credentials};
use crate::{CloudError, http};

pub(crate) const ISSUER: &str = "https://auth.openai.com";
pub(crate) const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub(crate) const CALLBACK_PORT: u16 = 1455;
pub(crate) const CALLBACK_PATH: &str = "/auth/callback";
pub(crate) const SCOPE: &str = "openid profile email offline_access";
pub(crate) const REFRESH_SCOPE: &str = "openid profile email";
pub(crate) const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(600);
/// The Mac app's auth session: 20 s between bytes, 30 s overall.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_HEAD: usize = 16_384;

/// Opens a URL in the user's browser. Called on a blocking thread.
pub(crate) type Opener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

#[derive(Clone, Debug)]
pub(crate) struct OAuthConfig {
    pub issuer: String,
    pub port: u16,
    pub sign_in_timeout: Duration,
}

impl OAuthConfig {
    pub fn production() -> Self {
        Self {
            issuer: ISSUER.into(),
            port: CALLBACK_PORT,
            sign_in_timeout: SIGN_IN_TIMEOUT,
        }
    }

    pub fn token_endpoint(&self) -> String {
        format!("{}/oauth/token", self.issuer)
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://localhost:{}{CALLBACK_PATH}", self.port)
    }

    pub fn authorize_url(&self, pkce: &Pkce, state: &str) -> String {
        let redirect_uri = self.redirect_uri();
        let query = [
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", redirect_uri.as_str()),
            ("scope", SCOPE),
            ("code_challenge", pkce.challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("state", state),
            ("originator", "codex_cli_rs"),
        ]
        .iter()
        .map(|(name, value)| format!("{}={}", percent_encode(name), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
        format!("{}/oauth/authorize?{query}", self.issuer)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn new() -> Self {
        Self::from_verifier(random_url_safe(64))
    }

    pub fn from_verifier(verifier: String) -> Self {
        let challenge = base64_url(&Sha256::digest(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
        }
    }
}

pub(crate) fn random_url_safe(byte_count: usize) -> String {
    let mut bytes = vec![0_u8; byte_count];
    // ThreadRng is a CSPRNG seeded from the operating system.
    rand::rng().fill_bytes(&mut bytes);
    base64_url(&bytes)
}

pub(crate) fn base64_url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Percent-encodes everything except RFC 3986 unreserved characters.
pub(crate) fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// `application/x-www-form-urlencoded`, fields sorted by name.
pub(crate) fn form_encoded(fields: &[(&str, &str)]) -> String {
    let mut fields = fields.to_vec();
    fields.sort_by(|a, b| a.0.cmp(b.0));
    fields
        .iter()
        .map(|(name, value)| format!("{}={}", percent_encode(name), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

#[derive(Serialize)]
struct RefreshRequest<'a> {
    client_id: &'a str,
    grant_type: &'a str,
    refresh_token: &'a str,
    scope: &'a str,
}

async fn token_request(request: reqwest::RequestBuilder) -> Result<TokenResponse, ChatGptError> {
    let response = request
        .timeout(TOKEN_TIMEOUT)
        .send()
        .await
        .map_err(|error| {
            log::warn!("ChatGPT token request failed: {error}");
            ChatGptError::Unreachable
        })?;
    let status = response.status().as_u16();
    let body = response
        .bytes()
        .await
        .map_err(|_| ChatGptError::Unreachable)?;
    if !(200..300).contains(&status) {
        return Err(ChatGptError::Service(status));
    }
    serde_json::from_slice(&body).map_err(|_| ChatGptError::InvalidResponse)
}

pub(crate) async fn exchange(
    config: &OAuthConfig,
    code: &str,
    pkce: &Pkce,
) -> Result<Credentials, ChatGptError> {
    let redirect_uri = config.redirect_uri();
    let body = form_encoded(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &redirect_uri),
        ("client_id", CLIENT_ID),
        ("code_verifier", &pkce.verifier),
    ]);
    let request = http::client()
        .post(config.token_endpoint())
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body);
    let response = token_request(request).await?;
    Credentials::make(
        &response.access_token,
        response.refresh_token.as_deref(),
        response.id_token.as_deref(),
        None,
    )
    .ok_or_else(|| ChatGptError::SignInFailed("ChatGPT did not return a usable account.".into()))
}

pub(crate) async fn refresh(
    config: &OAuthConfig,
    credentials: &Credentials,
) -> Result<Credentials, ChatGptError> {
    let request = http::client()
        .post(config.token_endpoint())
        .json(&RefreshRequest {
            client_id: CLIENT_ID,
            grant_type: "refresh_token",
            refresh_token: &credentials.refresh_token,
            scope: REFRESH_SCOPE,
        });
    let response = match token_request(request).await {
        // The refresh token expired, was revoked, or was already used.
        Err(ChatGptError::Service(400 | 401)) => return Err(ChatGptError::SessionExpired),
        result => result?,
    };
    Credentials::make(
        &response.access_token,
        response.refresh_token.as_deref(),
        response.id_token.as_deref(),
        Some(credentials),
    )
    .ok_or(ChatGptError::InvalidResponse)
}

/// Runs the whole browser sign-in and returns new credentials. `opener` is
/// called once the loopback listener is ready; `cancelled` aborts the wait.
pub(crate) async fn sign_in(
    config: &OAuthConfig,
    opener: Opener,
    cancelled: impl Future<Output = ()>,
) -> Result<Credentials, ChatGptError> {
    let pkce = Pkce::new();
    let state = random_url_safe(32);
    let server = CallbackServer::bind(config.port).await?;
    // The same as `config` in production; tests bind port 0.
    let config = &OAuthConfig {
        port: server.port(),
        ..config.clone()
    };

    let url = config.authorize_url(&pkce, &state);
    let opened = tokio::task::spawn_blocking(move || opener(&url))
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
    if let Err(error) = opened {
        log::warn!("Could not open the browser for ChatGPT sign-in: {error}");
        return Err(ChatGptError::SignInFailed(
            "The browser could not be opened.".into(),
        ));
    }

    let callback = tokio::select! {
        callback = server.next_callback() => callback?,
        () = tokio::time::sleep(config.sign_in_timeout) => {
            return Err(ChatGptError::SignInFailed("The browser sign-in timed out.".into()));
        }
        () = cancelled => return Err(ChatGptError::Cancelled),
    };

    if callback.parameters.get("state") != Some(&state) {
        callback
            .respond(Page::Failure(
                "This sign-in link was not started by WhisprGo.".into(),
            ))
            .await;
        return Err(ChatGptError::SignInFailed(
            "The browser returned an unexpected sign-in.".into(),
        ));
    }
    if let Some(error) = callback.parameters.get("error") {
        let detail = callback
            .parameters
            .get("error_description")
            .unwrap_or(error)
            .clone();
        callback.respond(Page::Failure(detail.clone())).await;
        return Err(ChatGptError::SignInFailed(detail));
    }
    let Some(code) = callback
        .parameters
        .get("code")
        .filter(|code| !code.is_empty())
        .cloned()
    else {
        callback
            .respond(Page::Failure("No authorization code was returned.".into()))
            .await;
        return Err(ChatGptError::SignInFailed(
            "No authorization code was returned.".into(),
        ));
    };

    let exchanged = match exchange(config, &code, &pkce).await {
        Err(ChatGptError::Service(status)) => Err(ChatGptError::SignInFailed(format!(
            "The sign-in server returned HTTP {status}."
        ))),
        result => result,
    };
    match exchanged {
        Ok(credentials) => {
            callback.respond(Page::Success).await;
            Ok(credentials)
        }
        Err(error) => {
            callback
                .respond(Page::Failure(CloudError::from(error.clone()).to_string()))
                .await;
            Err(error)
        }
    }
}

/// A one-shot HTTP listener bound to the loopback interface for the OAuth
/// redirect. It never accepts connections from other machines.
pub(crate) struct CallbackServer {
    listener: TcpListener,
}

pub(crate) enum Page {
    Success,
    Failure(String),
}

pub(crate) struct Callback {
    pub parameters: HashMap<String, String>,
    stream: TcpStream,
}

impl Callback {
    pub async fn respond(mut self, page: Page) {
        let (title, message) = match page {
            Page::Success => (
                "Signed in to WhisprGo".to_string(),
                "ChatGPT Mode is ready. You can close this tab.".to_string(),
            ),
            Page::Failure(reason) => ("Sign-in did not finish".to_string(), reason),
        };
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title>\n\
             <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
             <style>body{{font:15px \"Segoe UI\",system-ui,sans-serif;display:grid;place-items:center;min-height:100vh;margin:0;background:#f5f5f7;color:#1d1d1f}}\n\
             main{{text-align:center;padding:24px}}h1{{font-size:22px;font-weight:600;margin:0 0 8px}}p{{margin:0;color:#6e6e73}}\n\
             @media (prefers-color-scheme:dark){{body{{background:#1c1c1e;color:#f5f5f7}}p{{color:#a1a1a6}}}}</style></head>\n\
             <body><main><h1>{title}</h1><p>{message}</p></main></body></html>",
            title = escape_html(&title),
            message = escape_html(&message),
        );
        send(
            &mut self.stream,
            "200 OK",
            &html,
            "text/html; charset=utf-8",
        )
        .await;
        linger(self.stream);
    }
}

impl CallbackServer {
    /// Binds `127.0.0.1:port`; fails with `CallbackPortInUse` if taken.
    pub async fn bind(port: u16) -> Result<Self, ChatGptError> {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => Ok(Self { listener }),
            Err(error) => {
                log::warn!("ChatGPT sign-in could not listen on port {port}: {error}");
                Err(ChatGptError::CallbackPortInUse)
            }
        }
    }

    pub fn port(&self) -> u16 {
        self.listener
            .local_addr()
            .map(|address| address.port())
            .unwrap_or_default()
    }

    /// Waits for the redirect. Connections are served concurrently so an idle
    /// speculative browser connection cannot block the real request.
    /// Dropping the future closes every open connection.
    pub async fn next_callback(&self) -> Result<Callback, ChatGptError> {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        connections.spawn(handle_connection(stream));
                    }
                    Err(error) => {
                        log::debug!("Sign-in listener accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                },
                Some(finished) = connections.join_next(), if !connections.is_empty() => {
                    if let Ok(Some(result)) = finished {
                        return result;
                    }
                }
            }
        }
    }
}

async fn handle_connection(mut stream: TcpStream) -> Option<Result<Callback, ChatGptError>> {
    let head = read_request_head(&mut stream).await;
    if head.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&head);
    let target = text.split("\r\n").next().and_then(request_target);
    let Some((path, parameters)) = target.map(parse_target) else {
        send(
            &mut stream,
            "400 Bad Request",
            "Bad request",
            "text/plain; charset=utf-8",
        )
        .await;
        linger(stream);
        return None;
    };
    match path.as_str() {
        CALLBACK_PATH => Some(Ok(Callback { parameters, stream })),
        "/cancel" => {
            // Another sign-in tool asks the listener on this port to step aside.
            send(
                &mut stream,
                "200 OK",
                "Cancelled",
                "text/plain; charset=utf-8",
            )
            .await;
            linger(stream);
            Some(Err(ChatGptError::SignInFailed(
                "Another app started a sign-in.".into(),
            )))
        }
        _ => {
            send(
                &mut stream,
                "404 Not Found",
                "Not found",
                "text/plain; charset=utf-8",
            )
            .await;
            linger(stream);
            None
        }
    }
}

async fn read_request_head(stream: &mut TcpStream) -> Vec<u8> {
    let mut buffer = Vec::new();
    let read = async {
        let mut chunk = [0_u8; 8_192];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    buffer.extend_from_slice(&chunk[..count]);
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n")
                        || buffer.len() >= MAX_REQUEST_HEAD
                    {
                        break;
                    }
                }
            }
        }
    };
    let _ = tokio::time::timeout(REQUEST_READ_TIMEOUT, read).await;
    buffer
}

async fn send(stream: &mut TcpStream, status: &str, body: &str, content_type: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let write = async {
        stream.write_all(response.as_bytes()).await?;
        stream.flush().await
    };
    if let Ok(Err(error)) = tokio::time::timeout(Duration::from_secs(5), write).await {
        log::debug!("Sign-in response could not be sent: {error}");
    }
}

/// Lets the browser close the connection first, so the listening port is not
/// held by a TIME_WAIT socket on our side.
fn linger(mut stream: TcpStream) {
    tokio::spawn(async move {
        let mut buffer = [0_u8; 1_024];
        let drain = async {
            while let Ok(count) = stream.read(&mut buffer).await {
                if count == 0 {
                    break;
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
    });
}

/// The target of a `GET` request line, such as `/auth/callback?code=x`.
pub(crate) fn request_target(line: &str) -> Option<&str> {
    let mut parts = line.split(' ').filter(|part| !part.is_empty());
    let method = parts.next()?;
    let target = parts.next()?;
    (method == "GET" && target.starts_with('/')).then_some(target)
}

/// Splits a request target into its decoded path and query parameters.
pub(crate) fn parse_target(target: &str) -> (String, HashMap<String, String>) {
    let target = target.split('#').next().unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let parameters = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(name), percent_decode(value))
        })
        .collect();
    (percent_decode(path), parameters)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%'
            && let Some(hex) = bytes.get(index + 1..index + 3)
            && hex.iter().all(u8::is_ascii_hexdigit)
            && let Some(value) = std::str::from_utf8(hex)
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            decoded.push(value);
            index += 3;
            continue;
        }
        decoded.push(if byte == b'+' { b' ' } else { byte });
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Opens `url` in the default browser with `ShellExecuteW` (never through a
/// shell command line, which would split the URL at `&`).
#[cfg(windows)]
pub(crate) fn open_browser(url: &str) -> Result<(), String> {
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR, w};

    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("only web addresses can be opened".into());
    }
    let file = HSTRING::from(url);
    // SAFETY: plain Win32 calls with valid, NUL-terminated wide strings. COM
    // is initialised for this (blocking-pool) thread as ShellExecute asks and
    // released again before returning.
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let instance = ShellExecuteW(
            None,
            w!("open"),
            &file,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if com.is_ok() {
            CoUninitialize();
        }
        // Values above 32 mean success.
        let code = instance.0 as isize;
        if code > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecuteW failed with code {code}"))
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn open_browser(_url: &str) -> Result<(), String> {
    Err("opening a browser is only supported on Windows".into())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        CALLBACK_PATH, CLIENT_ID, CallbackServer, OAuthConfig, Page, Pkce, form_encoded,
        parse_target, request_target,
    };
    use crate::test_support::block_on;

    #[test]
    fn pkce_challenge_matches_rfc7636_example() {
        let pkce = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into());
        assert_eq!(
            pkce.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let fresh = Pkce::new();
        assert!(fresh.verifier.len() >= 43 && fresh.verifier.len() <= 128);
        assert!(
            fresh
                .verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_ne!(fresh.verifier, Pkce::new().verifier);
    }

    #[test]
    fn authorize_url_carries_pkce_state_and_loopback_redirect() {
        let pkce = Pkce::from_verifier("verifier-verifier-verifier-verifier-verifier".into());
        let url = OAuthConfig::production().authorize_url(&pkce, "state-1");
        assert!(url.starts_with("https://auth.openai.com/oauth/authorize?response_type=code&"));
        let (path, items) = parse_target(url.strip_prefix("https://auth.openai.com").unwrap());
        assert_eq!(path, "/oauth/authorize");
        assert_eq!(items["client_id"], CLIENT_ID);
        assert_eq!(items["redirect_uri"], "http://localhost:1455/auth/callback");
        assert_eq!(items["code_challenge"], pkce.challenge);
        assert_eq!(items["code_challenge_method"], "S256");
        assert_eq!(items["state"], "state-1");
        assert_eq!(items["scope"], "openid profile email offline_access");
        assert_eq!(items["id_token_add_organizations"], "true");
        assert_eq!(items["codex_cli_simplified_flow"], "true");
        assert_eq!(items["originator"], "codex_cli_rs");
        assert!(url.contains("scope=openid%20profile%20email%20offline_access"));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"));
    }

    #[test]
    fn form_encoding_escapes_reserved_characters() {
        let body = form_encoded(&[
            ("redirect_uri", "http://localhost:1455/auth/callback"),
            ("code", "a+b&c=d"),
        ]);
        assert_eq!(
            body,
            "code=a%2Bb%26c%3Dd&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"
        );
        assert_eq!(form_encoded(&[("x", "é ~")]), "x=%C3%A9%20~");
    }

    #[test]
    fn request_targets_and_queries_are_parsed() {
        assert_eq!(
            request_target("GET /auth/callback?code=x HTTP/1.1"),
            Some("/auth/callback?code=x")
        );
        assert_eq!(request_target("POST /auth/callback HTTP/1.1"), None);
        assert_eq!(request_target("GET http://evil/ HTTP/1.1"), None);
        assert_eq!(request_target("GET"), None);
        let (path, parameters) = parse_target(
            "/auth/callback?code=a%2Bb&state=xyz&error_description=Access+was%20denied&flag&bad=%zz%4",
        );
        assert_eq!(path, CALLBACK_PATH);
        assert_eq!(parameters["code"], "a+b");
        assert_eq!(parameters["state"], "xyz");
        assert_eq!(parameters["error_description"], "Access was denied");
        assert_eq!(parameters["flag"], "");
        assert_eq!(parameters["bad"], "%zz%4");
        assert_eq!(parse_target("/auth%2Fcallback").0, "/auth/callback");
    }

    #[test]
    fn loopback_server_delivers_callback_and_answers_browser() {
        block_on(async {
            let server = CallbackServer::bind(0).await.unwrap();
            let port = server.port();
            // An idle speculative connection must not block the real request.
            let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let next = server.next_callback();
            tokio::pin!(next);
            // Other requests are answered while the redirect is awaited.
            let favicon = tokio::select! {
                response = reqwest::get(format!("http://127.0.0.1:{port}/favicon.ico")) => response.unwrap(),
                _ = &mut next => panic!("favicon is not the callback"),
            };
            assert_eq!(favicon.status(), 404);
            let browser = tokio::spawn(reqwest::get(format!(
                "http://127.0.0.1:{port}/auth/callback?code=abc&state=xyz"
            )));
            let callback = tokio::time::timeout(Duration::from_secs(5), next)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(callback.parameters["code"], "abc");
            assert_eq!(callback.parameters["state"], "xyz");
            callback.respond(Page::Success).await;

            let response = browser.await.unwrap().unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert!(
                response
                    .text()
                    .await
                    .unwrap()
                    .contains("Signed in to WhisprGo")
            );
        });
    }

    #[test]
    fn failure_page_escapes_the_reason_and_cancel_path_stops_waiting() {
        block_on(async {
            let server = CallbackServer::bind(0).await.unwrap();
            let port = server.port();
            let browser = tokio::spawn(reqwest::get(format!(
                "http://127.0.0.1:{port}/auth/callback?state=1"
            )));
            let callback = server.next_callback().await.unwrap();
            callback
                .respond(Page::Failure("<script>\"x\" & y</script>".into()))
                .await;
            let html = browser.await.unwrap().unwrap().text().await.unwrap();
            assert!(html.contains("&lt;script&gt;&quot;x&quot; &amp; y&lt;/script&gt;"));
            assert!(!html.contains("<script>"));

            let cancel = tokio::spawn(reqwest::get(format!("http://127.0.0.1:{port}/cancel")));
            match server.next_callback().await {
                Err(super::ChatGptError::SignInFailed(reason)) => {
                    assert_eq!(reason, "Another app started a sign-in.")
                }
                _ => panic!("expected the cancel request to stop the sign-in"),
            }
            assert_eq!(
                cancel.await.unwrap().unwrap().text().await.unwrap(),
                "Cancelled"
            );
        });
    }

    #[test]
    fn port_in_use_is_reported_and_the_port_is_reusable_after_a_sign_in() {
        block_on(async {
            let server = CallbackServer::bind(0).await.unwrap();
            let port = server.port();
            assert_eq!(
                CallbackServer::bind(port).await.err(),
                Some(super::ChatGptError::CallbackPortInUse)
            );

            let browser = tokio::spawn(reqwest::get(format!(
                "http://127.0.0.1:{port}/auth/callback?code=c"
            )));
            server
                .next_callback()
                .await
                .unwrap()
                .respond(Page::Success)
                .await;
            browser.await.unwrap().unwrap().text().await.unwrap();
            drop(server);
            tokio::time::sleep(Duration::from_millis(100)).await;
            // A second sign-in right after the first can listen again.
            assert!(CallbackServer::bind(port).await.is_ok());
        });
    }

    #[test]
    fn only_web_addresses_are_opened() {
        assert!(super::open_browser("file:///C:/Windows/System32/calc.exe").is_err());
        assert!(super::open_browser("calc.exe").is_err());
    }
}
