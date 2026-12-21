//! The shared, pooled HTTP client and connection prewarming.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;

use crate::CloudError;

/// Calls within this interval of the last warm-up for the same origin are
/// ignored, because that connection is still open (the Mac app uses 8 s).
const PREWARM_INTERVAL: Duration = Duration::from_secs(8);
const PREWARM_TIMEOUT: Duration = Duration::from_secs(10);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Generic product token only: nothing that identifies the user or machine.
        .user_agent(format!("WhisprGo/{} (Windows)", whisprgo_core::APP_VERSION))
        .use_native_tls()
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(4)
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        // Credentials (bearer tokens, API key headers) must never follow a
        // redirect to another host. None of the services redirect.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|error| {
            log::error!("Could not configure the HTTP client: {error}");
            reqwest::Client::new()
        })
});

static LAST_WARM: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);

/// The process-wide HTTP client (HTTP/2, connection pool, native TLS).
pub fn client() -> reqwest::Client {
    CLIENT.clone()
}

/// Opens a connection to `url`'s origin with a credential-free HEAD request
/// (fire and forget, inside the shared runtime) so the request after release
/// skips DNS, TCP, and TLS setup. Nothing is sent that identifies the user.
pub fn prewarm(url: &str) {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return;
    };
    if !matches!(parsed.scheme(), "https" | "http") {
        return;
    }
    let origin = parsed.origin().ascii_serialization();
    let now = Instant::now();
    {
        let mut last = LAST_WARM.lock();
        if let Some(previous) = last.get(&origin)
            && now.duration_since(*previous) <= PREWARM_INTERVAL
        {
            return;
        }
        last.insert(origin, now);
    }
    let client = client();
    whisprgo_core::rt::spawn(async move {
        // The answer (usually 404/405) does not matter; the pooled connection does.
        if let Err(error) = client.head(parsed).timeout(PREWARM_TIMEOUT).send().await {
            log::debug!("Connection prewarm failed: {error}");
        }
    });
}

/// Network failures (DNS, connect, TLS, timeouts, resets) before a complete
/// response arrived.
pub(crate) fn network_error(error: reqwest::Error) -> CloudError {
    log::warn!("Cloud request failed: {error}");
    CloudError::Unreachable
}

/// `{"error":{"message":"..."}}`, the error envelope OpenAI and Google share.
pub(crate) fn api_error_message(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Envelope {
        error: ApiError,
    }
    #[derive(Deserialize)]
    struct ApiError {
        message: String,
    }
    serde_json::from_slice::<Envelope>(body)
        .ok()
        .map(|envelope| envelope.error.message)
}

/// Sends `request` and reads the whole body.
pub(crate) async fn send(
    request: reqwest::RequestBuilder,
) -> Result<(u16, reqwest::header::HeaderMap, Vec<u8>), CloudError> {
    let response = request.send().await.map_err(network_error)?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.bytes().await.map_err(network_error)?;
    Ok((status, headers, body.to_vec()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::test_support::{MockResponse, MockServer, block_on};

    #[test]
    fn prewarm_sends_one_credential_free_head_per_origin() {
        block_on(async {
            let first = MockServer::start(|_| MockResponse::status(405));
            let second = MockServer::start(|_| MockResponse::status(405));
            for _ in 0..3 {
                // Repeated warm-ups while the connection is open are ignored,
                // also for other paths on the same origin.
                super::prewarm(&first.url("/v1/audio/transcriptions"));
                super::prewarm(&first.url("/v1/responses"));
                super::prewarm(&second.url("/v1beta/interactions"));
            }
            tokio::time::sleep(Duration::from_millis(400)).await;

            for (server, path) in [
                (&first, "/v1/audio/transcriptions"),
                (&second, "/v1beta/interactions"),
            ] {
                let requests = server.requests();
                assert_eq!(requests.len(), 1, "one HEAD per origin");
                let request = &requests[0];
                assert_eq!(request.method, "HEAD");
                assert_eq!(request.path, path);
                assert!(request.header("authorization").is_none());
                assert!(request.header("x-goog-api-key").is_none());
                assert!(request.header("cookie").is_none());
                let agent = request.header("user-agent").unwrap();
                assert!(
                    agent.starts_with("WhisprGo/") && agent.ends_with("(Windows)"),
                    "{agent}"
                );
            }
        });
    }

    #[test]
    fn prewarm_ignores_invalid_urls() {
        super::prewarm("not a url");
        super::prewarm("file:///C:/Windows");
    }
}
