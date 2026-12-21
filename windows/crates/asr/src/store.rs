//! Model downloads and on-disk layout.
//!
//! Every model lives in its own directory under
//! `whisprgo_core::paths::models_dir()`, named after its ID
//! (`local.parakeet.v3` → `local_parakeet_v3`), so removing one never touches
//! another. Files come from a pinned Hugging Face revision (see `sources`):
//! each is streamed into `<name>.partial` (resumed with HTTP Range requests),
//! checked against its size and SHA-256, and renamed into place.
//! `manifest.json` is written last; `is_downloaded` only reads it and compares
//! file sizes, so it never hashes.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use futures::StreamExt;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, RANGE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use whisprgo_core::TranscriptionModel;
use whisprgo_core::paths::{models_dir, write_atomic};

use crate::progress::ProgressRelay;
use crate::sources::{self, ModelSource, RemoteFile};

const MANIFEST: &str = "manifest.json";
const MANIFEST_VERSION: u32 = 1;
const PARTIAL_SUFFIX: &str = ".partial";
const MAX_ATTEMPTS: u32 = 5;
/// A response that delivers nothing for this long is retried (resuming).
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_BUFFER: usize = 1 << 20;

/// Whether every file `model` needs is present and verified. `false` for cloud models.
pub fn is_downloaded(model: &TranscriptionModel) -> bool {
    sources::source_for(model)
        .is_some_and(|source| is_complete(&model_dir(model), model.id, source))
}

/// The model's isolated directory (may not exist yet).
pub fn model_dir(model: &TranscriptionModel) -> PathBuf {
    models_dir().join(safe_component(model.id))
}

/// Bytes on disk for `model`: the whole model directory, including a
/// partially downloaded file, so the UI can offer to reclaim it. `None` when
/// nothing is stored (and for cloud models).
pub fn disk_usage(model: &TranscriptionModel) -> Option<u64> {
    if !model.is_local() {
        return None;
    }
    let total = directory_size(&model_dir(model));
    (total > 0).then_some(total)
}

/// Downloads (resuming partial files when possible) and verifies `model`.
/// `progress` receives `0.0..=1.0`, coalesced to at most ~10 updates/second.
/// Must run inside the shared Tokio runtime.
///
/// Concurrent calls for the same model wait for the first one, mirroring its
/// progress, and then return at once. Dropping the future stops the download;
/// the next call resumes it.
pub async fn download(
    model: &'static TranscriptionModel,
    progress: impl Fn(f64) + Send + Sync + 'static,
) -> anyhow::Result<()> {
    let relay = ProgressRelay::new(progress);
    download_reporting(model, &|value| relay.send(value)).await
}

/// Deletes the model's directory. Never touches other models. Fails while
/// the model is downloading. A resident model keeps working from memory until
/// released; call `TranscriptionRuntime::release` first to free it as well.
pub fn remove(model: &TranscriptionModel) -> anyhow::Result<()> {
    if !model.is_local() {
        return Ok(());
    }
    let lock = model_lock(model.id);
    let _exclusive = lock
        .gate
        .try_lock()
        .map_err(|_| anyhow!("{} is still downloading", model.name))?;

    let root = models_dir();
    let dir = model_dir(model);
    if dir.parent() != Some(root.as_path()) || dir == root {
        bail!(
            "refusing to remove {}: it is not a model directory",
            dir.display()
        );
    }
    if !dir.exists() {
        return Ok(());
    }
    // Invalidate first, so a partly failed removal never looks downloaded.
    remove_file_if_exists(&dir.join(MANIFEST))?;
    std::fs::remove_dir_all(&dir).with_context(|| format!("couldn't remove {}", dir.display()))
}

/// [`download`] without its own coalescing, for callers that already relay.
pub(crate) async fn download_reporting(
    model: &'static TranscriptionModel,
    report: &(dyn Fn(f64) + Send + Sync),
) -> anyhow::Result<()> {
    let source = sources::source_for(model)
        .ok_or_else(|| anyhow!("{} is not an on-device model", model.name))?;
    let lock = model_lock(model.id);

    // One download per model at a time; later callers mirror its progress.
    let _exclusive = {
        let mut mirrored = lock.progress.subscribe();
        let acquire = lock.gate.lock();
        tokio::pin!(acquire);
        loop {
            tokio::select! {
                guard = &mut acquire => break guard,
                Ok(()) = mirrored.changed() => report(*mirrored.borrow_and_update()),
            }
        }
    };

    let dir = model_dir(model);
    if is_complete(&dir, model.id, source) {
        report(1.0);
        return Ok(());
    }
    lock.progress.send_replace(0.0);
    let publish = |value: f64| {
        lock.progress.send_replace(value);
        report(value);
    };
    log::info!(
        "downloading {} from {}@{}",
        model.id,
        source.repo,
        &source.revision[..12]
    );
    let result = download_files(&client(), &hub_endpoint(), &dir, model.id, source, &publish).await;
    match &result {
        Ok(()) => log::info!("downloaded {} to {}", model.id, dir.display()),
        Err(error) => log::warn!("download of {} failed: {error:#}", model.id),
    }
    result.with_context(|| format!("couldn't download {}", model.name))
}

// ---------------------------------------------------------------------------
// Layout and manifest

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    model_id: String,
    repo: String,
    revision: String,
    files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ManifestFile {
    path: String,
    size: u64,
    sha256: String,
}

impl Manifest {
    fn for_source(model_id: &str, source: &ModelSource) -> Self {
        Self {
            version: MANIFEST_VERSION,
            model_id: model_id.to_owned(),
            repo: source.repo.to_owned(),
            revision: source.revision.to_owned(),
            files: source
                .files
                .iter()
                .map(|file| ManifestFile {
                    path: file.path.to_owned(),
                    size: file.size,
                    sha256: file.sha256.to_owned(),
                })
                .collect(),
        }
    }
}

/// Letters and digits survive; everything else becomes `_` (as on the Mac).
fn safe_component(model_id: &str) -> String {
    model_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// The manifest matches this exact source and every file has its size.
/// Cheap: one small read and a `stat` per file.
fn is_complete(dir: &Path, model_id: &str, source: &ModelSource) -> bool {
    let Ok(bytes) = std::fs::read(dir.join(MANIFEST)) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
        return false;
    };
    manifest == Manifest::for_source(model_id, source)
        && source.files.iter().all(|file| {
            std::fs::metadata(dir.join(file.path))
                .is_ok_and(|meta| meta.is_file() && meta.len() == file.size)
        })
}

fn directory_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => directory_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        })
        .sum()
}

fn remove_file_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Removes leftovers (another revision's files) from a model directory.
fn remove_strays(dir: &Path, source: &ModelSource) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let keep = name == MANIFEST || source.files.iter().any(|file| name == file.path);
        if keep {
            continue;
        }
        let path = entry.path();
        let removed = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = removed {
            log::warn!("couldn't remove stale {}: {error}", path.display());
        }
    }
}

// ---------------------------------------------------------------------------
// Per-model download lock

struct ModelLock {
    gate: tokio::sync::Mutex<()>,
    /// Raw progress of the download in flight, for callers waiting on `gate`.
    progress: watch::Sender<f64>,
}

fn model_lock(model_id: &'static str) -> Arc<ModelLock> {
    static LOCKS: LazyLock<parking_lot::Mutex<HashMap<&'static str, Arc<ModelLock>>>> =
        LazyLock::new(Default::default);
    LOCKS
        .lock()
        .entry(model_id)
        .or_insert_with(|| {
            Arc::new(ModelLock {
                gate: tokio::sync::Mutex::new(()),
                progress: watch::Sender::new(0.0),
            })
        })
        .clone()
}

// ---------------------------------------------------------------------------
// Transfer

fn client() -> reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent(format!(
                "{}/{}",
                whisprgo_core::APP_NAME,
                whisprgo_core::APP_VERSION
            ))
            .connect_timeout(Duration::from_secs(20))
            .build()
            .expect("HTTP client")
    });
    CLIENT.clone()
}

/// `HF_ENDPOINT` selects a Hugging Face mirror, as in Hugging Face's own
/// tools. Downloads are verified by hash, so a mirror cannot alter a model.
fn hub_endpoint() -> String {
    std::env::var("HF_ENDPOINT")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| value.starts_with("https://") || value.starts_with("http://"))
        .unwrap_or_else(|| "https://huggingface.co".to_owned())
}

fn file_url(endpoint: &str, source: &ModelSource, file: &RemoteFile) -> String {
    format!(
        "{endpoint}/{}/resolve/{}/{}",
        source.repo, source.revision, file.path
    )
}

async fn download_files(
    client: &reqwest::Client,
    endpoint: &str,
    dir: &Path,
    model_id: &str,
    source: &ModelSource,
    report: &(dyn Fn(f64) + Send + Sync),
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("couldn't create {}", dir.display()))?;
    // A manifest must never vouch for files that are about to change.
    remove_file_if_exists(&dir.join(MANIFEST))?;

    let total = source.total_bytes().max(1) as f64;
    let mut done = 0u64;
    report(0.0);
    for file in source.files {
        let base = done;
        let on_bytes = |bytes: u64| report((base + bytes.min(file.size)) as f64 / total);
        let url = file_url(endpoint, source, file);
        fetch_verified(client, &url, file, dir, &on_bytes)
            .await
            .with_context(|| format!("{} failed", file.path))?;
        done += file.size;
    }
    remove_strays(dir, source);
    let manifest = serde_json::to_vec_pretty(&Manifest::for_source(model_id, source))?;
    write_atomic(&dir.join(MANIFEST), &manifest).context("couldn't write the model manifest")?;
    report(1.0);
    Ok(())
}

/// Makes `dir/<file.path>` exist with the expected contents.
async fn fetch_verified(
    client: &reqwest::Client,
    url: &str,
    file: &RemoteFile,
    dir: &Path,
    on_bytes: &(dyn Fn(u64) + Send + Sync),
) -> anyhow::Result<()> {
    let target = dir.join(file.path);
    let partial = dir.join(format!("{}{PARTIAL_SUFFIX}", file.path));

    // Files are only renamed into place after verification, but without a
    // manifest the previous run did not finish, so check the hash again.
    if let Ok(meta) = std::fs::metadata(&target) {
        if meta.len() == file.size
            && hash_prefix(&target, file.size).await?.finalize()[..] == hex_decode(file.sha256)?
        {
            on_bytes(file.size);
            return Ok(());
        }
        std::fs::remove_file(&target)
            .with_context(|| format!("couldn't replace {}", target.display()))?;
    }

    let mut attempt = 0;
    loop {
        attempt += 1;
        match fetch_once(client, url, file, &partial, on_bytes).await {
            Ok(()) => break,
            Err(Failure::Fatal(error)) => return Err(error),
            Err(Failure::Retry(error)) if attempt >= MAX_ATTEMPTS => return Err(error),
            Err(Failure::Retry(error)) => {
                let delay = retry_delay(attempt);
                log::warn!(
                    "{} attempt {attempt} failed ({error:#}); retrying in {delay:?}",
                    file.path
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
    std::fs::rename(&partial, &target)
        .with_context(|| format!("couldn't move {} into place", target.display()))
}

fn retry_delay(attempt: u32) -> Duration {
    let base = if cfg!(test) {
        Duration::from_millis(5)
    } else {
        Duration::from_secs(1)
    };
    base * 2u32.pow(attempt.saturating_sub(1).min(4))
}

enum Failure {
    /// Network trouble or corrupt data: try again (resuming when possible).
    Retry(anyhow::Error),
    /// Retrying cannot help (HTTP 404, disk full, ...).
    Fatal(anyhow::Error),
}

fn retry(error: impl Into<anyhow::Error>) -> Failure {
    Failure::Retry(error.into())
}

fn fatal(error: impl Into<anyhow::Error>) -> Failure {
    Failure::Fatal(error.into())
}

/// One request: resumes `partial`, streams the rest while hashing, and
/// verifies size and SHA-256. A corrupt partial file is deleted.
async fn fetch_once(
    client: &reqwest::Client,
    url: &str,
    file: &RemoteFile,
    partial: &Path,
    on_bytes: &(dyn Fn(u64) + Send + Sync),
) -> Result<(), Failure> {
    let expected = hex_decode(file.sha256).map_err(fatal)?;
    let mut have = std::fs::metadata(partial).map_or(0, |meta| meta.len());
    if have > file.size {
        remove_file_if_exists(partial).map_err(fatal)?;
        have = 0;
    }
    let mut hasher = if have > 0 {
        hash_prefix(partial, have).await.map_err(fatal)?
    } else {
        Sha256::new()
    };
    on_bytes(have);

    if have < file.size {
        let mut request = client.get(url);
        if have > 0 {
            request = request.header(RANGE, format!("bytes={have}-"));
        }
        let response = request.send().await.map_err(retry)?;
        let status = response.status();
        let resumed = match status {
            StatusCode::PARTIAL_CONTENT if have > 0 => {
                let starts_at = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(content_range_start);
                if starts_at != Some(have) {
                    remove_file_if_exists(partial).map_err(fatal)?;
                    return Err(retry(anyhow!(
                        "server resumed at {starts_at:?} instead of byte {have}"
                    )));
                }
                true
            }
            StatusCode::OK => false,
            StatusCode::RANGE_NOT_SATISFIABLE => {
                remove_file_if_exists(partial).map_err(fatal)?;
                return Err(retry(anyhow!("server rejected resuming at byte {have}")));
            }
            status
                if status.is_server_error()
                    || status == StatusCode::REQUEST_TIMEOUT
                    || status == StatusCode::TOO_MANY_REQUESTS =>
            {
                return Err(retry(anyhow!("HTTP {status}")));
            }
            status => return Err(fatal(anyhow!("HTTP {status} for {url}"))),
        };
        if !resumed {
            have = 0;
            hasher = Sha256::new();
        }

        // Plain std writes into a 1 MiB buffer: they land in the page cache
        // in well under a millisecond, and the buffer is flushed on every
        // exit path (including cancellation), so the length of the partial
        // file always matches what was hashed.
        let handle = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(resumed)
            .truncate(!resumed)
            .open(partial)
            .map_err(|error| {
                fatal(anyhow!(error).context(format!("couldn't write {}", partial.display())))
            })?;
        let mut writer = std::io::BufWriter::with_capacity(WRITE_BUFFER, handle);
        let mut stream = response.bytes_stream();
        let streamed: Result<(), Failure> = async {
            loop {
                let next = tokio::time::timeout(STALL_TIMEOUT, stream.next())
                    .await
                    .map_err(|_| retry(anyhow!("no data for {STALL_TIMEOUT:?}")))?;
                let Some(chunk) = next else { return Ok(()) };
                let chunk = chunk.map_err(retry)?;
                if have + chunk.len() as u64 > file.size {
                    return Err(retry(anyhow!("server sent more than {} bytes", file.size)));
                }
                writer
                    .write_all(&chunk)
                    .map_err(|error| fatal(anyhow!(error).context("couldn't save the download")))?;
                hasher.update(&chunk);
                have += chunk.len() as u64;
                on_bytes(have);
            }
        }
        .await;
        let flushed = writer
            .into_inner()
            .map_err(|error| error.into_error())
            .and_then(|handle| handle.sync_data());
        streamed?;
        flushed.map_err(|error| fatal(anyhow!(error).context("couldn't save the download")))?;
        if have < file.size {
            return Err(retry(anyhow!(
                "connection closed after {have} of {} bytes",
                file.size
            )));
        }
    }

    if hasher.finalize()[..] != expected[..] {
        remove_file_if_exists(partial).map_err(fatal)?;
        return Err(retry(anyhow!("checksum mismatch")));
    }
    Ok(())
}

/// `bytes 1000-1999/2000` → 1000.
fn content_range_start(value: &str) -> Option<u64> {
    let range = value.trim().strip_prefix("bytes")?.trim_start();
    let (start, _) = range.split_once('-')?;
    start.trim().parse().ok()
}

/// SHA-256 state after the first `length` bytes of `path`, on a blocking thread.
async fn hash_prefix(path: &Path, length: u64) -> anyhow::Result<Sha256> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> anyhow::Result<Sha256> {
        let file = std::fs::File::open(&path)
            .with_context(|| format!("couldn't read {}", path.display()))?;
        let mut reader = std::io::BufReader::with_capacity(WRITE_BUFFER, file.take(length));
        let mut hasher = Sha256::new();
        std::io::copy(&mut reader, &mut hasher)?;
        Ok(hasher)
    })
    .await
    .context("hashing task failed")?
}

fn hex_decode(hex: &str) -> anyhow::Result<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        bail!("bad SHA-256 {hex:?}");
    }
    let mut out = [0u8; 32];
    for (index, pair) in bytes.chunks(2).enumerate() {
        let text = std::str::from_utf8(pair)?;
        out[index] =
            u8::from_str_radix(text, 16).with_context(|| format!("bad SHA-256 {hex:?}"))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::sources::Layout;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "whisprgo-asr-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256_hex(bytes: &[u8]) -> &'static str {
        let digest = Sha256::digest(bytes);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Box::leak(hex.into_boxed_str())
    }

    fn payload(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn source_for_files(files: &[(&'static str, &[u8])]) -> &'static ModelSource {
        let files: Vec<RemoteFile> = files
            .iter()
            .map(|(path, bytes)| RemoteFile {
                path,
                size: bytes.len() as u64,
                sha256: sha256_hex(bytes),
            })
            .collect();
        Box::leak(Box::new(ModelSource {
            repo: "test/repo",
            revision: "0123456789012345678901234567890123456789",
            layout: Layout::Whisper {
                encoder: "a",
                decoder: "b",
                tokens: "c",
                multilingual: false,
            },
            files: Box::leak(files.into_boxed_slice()),
        }))
    }

    /// Minimal HTTP/1.1 file server with Range support. The first
    /// `drop_first` responses are cut off halfway through the body.
    struct TestServer {
        endpoint: String,
        requests: Arc<AtomicUsize>,
        ranges: Arc<parking_lot::Mutex<Vec<Option<u64>>>>,
    }

    async fn serve(files: HashMap<String, Vec<u8>>, drop_first: usize) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let ranges = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let files = Arc::new(files);
        let (count, seen) = (requests.clone(), ranges.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let files = files.clone();
                let index = count.fetch_add(1, Ordering::SeqCst);
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let name = path.rsplit('/').next().unwrap_or("").to_owned();
                    let range = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_owned)
                        })
                        .and_then(|r| r.trim_end_matches('-').parse::<u64>().ok());
                    seen.lock().push(range);
                    let Some(body) = files.get(&name) else {
                        let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    };
                    let start = range.unwrap_or(0) as usize;
                    let rest = &body[start..];
                    let header = match range {
                        Some(_) => format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                            rest.len(),
                            start,
                            body.len() - 1,
                            body.len()
                        ),
                        None => format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            rest.len()
                        ),
                    };
                    let _ = socket.write_all(header.as_bytes()).await;
                    if index < drop_first {
                        let _ = socket.write_all(&rest[..rest.len() / 2]).await;
                        let _ = socket.flush().await;
                        return; // cut the connection mid-body
                    }
                    let _ = socket.write_all(rest).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        TestServer {
            endpoint,
            requests,
            ranges,
        }
    }

    fn files_map(files: &[(&'static str, &[u8])]) -> HashMap<String, Vec<u8>> {
        files
            .iter()
            .map(|(name, bytes)| (name.to_string(), bytes.to_vec()))
            .collect()
    }

    #[test]
    fn safe_components_match_the_mac() {
        assert_eq!(safe_component("local.parakeet.v3"), "local_parakeet_v3");
        assert_eq!(safe_component("local.large.turbo"), "local_large_turbo");
    }

    #[test]
    fn manifest_must_match_source_and_sizes() {
        let dir = temp_dir("manifest");
        let a = payload(1000, 1);
        let b = payload(10, 2);
        let source = source_for_files(&[("a.onnx", &a), ("b.txt", &b)]);
        assert!(!is_complete(&dir, "m", source));

        std::fs::write(dir.join("a.onnx"), &a).unwrap();
        std::fs::write(dir.join("b.txt"), &b).unwrap();
        assert!(
            !is_complete(&dir, "m", source),
            "files without a manifest are not complete"
        );

        let manifest = serde_json::to_vec(&Manifest::for_source("m", source)).unwrap();
        std::fs::write(dir.join(MANIFEST), &manifest).unwrap();
        assert!(is_complete(&dir, "m", source));
        assert!(
            !is_complete(&dir, "other", source),
            "manifest of another model"
        );

        // Another revision of the same files is not this download.
        let mut moved = *source;
        moved.revision = "ffffffffffffffffffffffffffffffffffffffff";
        assert!(!is_complete(&dir, "m", &moved));

        // A truncated file fails the cheap size check.
        std::fs::write(dir.join("b.txt"), &b[..5]).unwrap();
        assert!(!is_complete(&dir, "m", source));

        std::fs::write(dir.join(MANIFEST), b"{ not json").unwrap();
        assert!(!is_complete(&dir, "m", source));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_content_range() {
        assert_eq!(content_range_start("bytes 1000-1999/2000"), Some(1000));
        assert_eq!(content_range_start("bytes 0-0/*"), Some(0));
        assert_eq!(content_range_start("items 1-2/3"), None);
    }

    #[test]
    fn decodes_hex() {
        let hex = sha256_hex(b"abc");
        assert_eq!(hex_decode(hex).unwrap()[..], Sha256::digest(b"abc")[..]);
        assert!(hex_decode("zz").is_err());
    }

    #[test]
    fn downloads_resumes_and_verifies() {
        whisprgo_core::rt::block_on(async {
            let a = payload(300_000, 3);
            let b = payload(1_234, 4);
            let files = [("a.onnx", a.as_slice()), ("b.txt", b.as_slice())];
            let source = source_for_files(&files);
            // The first two responses break off halfway.
            let server = serve(files_map(&files), 2).await;
            let dir = temp_dir("download");
            std::fs::write(dir.join("stale-other-revision.onnx"), b"old").unwrap();

            let values = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let sink = values.clone();
            let report = move |v: f64| sink.lock().push(v);
            download_files(&client(), &server.endpoint, &dir, "m", source, &report)
                .await
                .unwrap();

            assert_eq!(std::fs::read(dir.join("a.onnx")).unwrap(), a);
            assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b);
            assert!(!dir.join("a.onnx.partial").exists());
            assert!(!dir.join("stale-other-revision.onnx").exists());
            assert!(is_complete(&dir, "m", source));

            // Resumed from where the broken responses stopped.
            let ranges = server.ranges.lock().clone();
            assert_eq!(ranges[0], None);
            assert_eq!(ranges[1], Some(150_000));
            assert_eq!(ranges[2], Some(225_000));
            assert_eq!(server.requests.load(Ordering::SeqCst), 4);

            let values = values.lock();
            assert_eq!(*values.last().unwrap(), 1.0);
            assert!(
                values.windows(2).all(|w| w[0] <= w[1]),
                "progress went backwards"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn corrupt_partial_and_bad_hash_are_discarded() {
        whisprgo_core::rt::block_on(async {
            let good = payload(50_000, 5);
            let files = [("a.onnx", good.as_slice())];
            let source = source_for_files(&files);
            let server = serve(files_map(&files), 0).await;
            let dir = temp_dir("corrupt");

            // A partial file whose bytes don't match: resuming yields a bad
            // hash, the partial is dropped, and the retry starts over.
            std::fs::write(dir.join("a.onnx.partial"), payload(20_000, 99)).unwrap();
            download_files(&client(), &server.endpoint, &dir, "m", source, &|_| {})
                .await
                .unwrap();
            assert_eq!(std::fs::read(dir.join("a.onnx")).unwrap(), good);
            assert_eq!(*server.ranges.lock(), vec![Some(20_000), None]);

            // The server's bytes never match: give up after MAX_ATTEMPTS.
            let mut wrong = *source;
            let bad = [RemoteFile {
                path: "a.onnx",
                size: good.len() as u64,
                sha256: sha256_hex(b"other"),
            }];
            wrong.files = Box::leak(Box::new(bad));
            let dir2 = temp_dir("badhash");
            let error = download_files(&client(), &server.endpoint, &dir2, "m", &wrong, &|_| {})
                .await
                .unwrap_err();
            assert!(
                format!("{error:#}").contains("checksum mismatch"),
                "{error:#}"
            );
            assert!(!dir2.join("a.onnx").exists());
            assert!(!dir2.join("a.onnx.partial").exists());
            assert!(!is_complete(&dir2, "m", &wrong));
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&dir2);
        });
    }

    #[test]
    fn missing_files_fail_without_retrying() {
        whisprgo_core::rt::block_on(async {
            let server = serve(HashMap::new(), 0).await;
            let source = source_for_files(&[("a.onnx", b"abc")]);
            let dir = temp_dir("missing");
            let error = download_files(&client(), &server.endpoint, &dir, "m", source, &|_| {})
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("404"), "{error:#}");
            assert_eq!(server.requests.load(Ordering::SeqCst), 1);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn verified_files_in_place_are_kept() {
        whisprgo_core::rt::block_on(async {
            let a = payload(10_000, 6);
            let files = [("a.onnx", a.as_slice())];
            let source = source_for_files(&files);
            let server = serve(files_map(&files), 0).await;
            let dir = temp_dir("inplace");
            std::fs::write(dir.join("a.onnx"), &a).unwrap();
            download_files(&client(), &server.endpoint, &dir, "m", source, &|_| {})
                .await
                .unwrap();
            assert_eq!(server.requests.load(Ordering::SeqCst), 0);
            assert!(is_complete(&dir, "m", source));
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
