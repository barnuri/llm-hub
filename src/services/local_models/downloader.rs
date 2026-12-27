//! Resumable file download: `<file>.part`, `Range`, a file lock, a checksum and a disk preflight.

use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::{Response, StatusCode};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;

use super::hardware::free_disk_bytes;
use crate::services::http_client;
use crate::utils::hex::to_hex;

/// Disk space a download leaves free.
pub const DISK_RESERVE_BYTES: u64 = 10 * 1_073_741_824;

/// How long a transfer may stay silent before it fails.
const STALL_TIMEOUT: Duration = Duration::from_mins(1);

/// Size of one range request of a parallel transfer. The window holds these in memory.
const CHUNK_BYTES: u64 = 16 << 20;

/// Range requests one file runs at the same time.
const CONNECTIONS: usize = 8;

/// Tries of one range request before the download fails.
const CHUNK_TRIES: u32 = 3;

/// One file to download.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileSpec {
    pub url: String,
    pub dest: PathBuf,
    /// Expected size in bytes, when the source reports it.
    pub size: Option<u64>,
    /// Expected SHA-256 in hex, when the source reports it.
    pub sha256: Option<String>,
}

/// How a download reached its destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Downloaded,
    /// An identical file was already there.
    Reused,
}

/// Why a download did not finish.
#[derive(Debug)]
pub enum DownloadError {
    /// The caller asked the transfer to stop. The part file stays.
    Stopped,
    /// Another process writes the same part file.
    Locked,
    DiskFull {
        needed: u64,
        free: u64,
    },
    /// The SHA-256 differs. The downloader deleted the part file.
    Checksum,
    /// The destination holds a different file.
    Conflict(PathBuf),
    Status(StatusCode),
    /// The server resumed at another offset than the requested one.
    BadRange,
    Incomplete {
        got: u64,
        expected: u64,
    },
    Http(reqwest::Error),
    Io(io::Error),
}

impl fmt::Display for DownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => f.write_str("the download stopped"),
            Self::Locked => f.write_str("another process is downloading this file"),
            Self::DiskFull { needed, free } => write!(
                f,
                "not enough disk space: {needed} bytes needed with the reserve, {free} free"
            ),
            Self::Checksum => f.write_str("the SHA-256 checksum does not match"),
            Self::Conflict(path) => write!(f, "a different file exists at {}", path.display()),
            Self::Status(status) => write!(f, "the server answered {status}"),
            Self::BadRange => f.write_str("the server resumed at the wrong offset"),
            Self::Incomplete { got, expected } => {
                write!(f, "the transfer ended at {got} of {expected} bytes")
            }
            Self::Http(error) => write!(f, "the request failed: {error}"),
            Self::Io(error) => write!(f, "a file operation failed: {error}"),
        }
    }
}

impl std::error::Error for DownloadError {}

impl From<io::Error> for DownloadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<reqwest::Error> for DownloadError {
    fn from(error: reqwest::Error) -> Self {
        // A redirect target can carry a signed query, so the message leaves the URL out.
        Self::Http(error.without_url())
    }
}

/// Receives the bytes on disk and the total size of the current file.
pub type Progress<'a> = &'a (dyn Fn(u64, Option<u64>) + Send + Sync);

/// Downloads files with one pooled HTTP client.
#[derive(Debug, Clone)]
pub struct Downloader {
    client: reqwest::Client,
    free_disk: fn(&Path) -> Option<u64>,
    chunk_bytes: u64,
}

impl Downloader {
    /// # Errors
    /// Returns the error of the HTTP client builder.
    pub fn new() -> Result<Self, reqwest::Error> {
        Self::with_free_disk(free_disk_bytes)
    }

    /// Like [`Downloader::new`], with another free-disk probe.
    ///
    /// # Errors
    /// Returns the error of the HTTP client builder.
    pub fn with_free_disk(free_disk: fn(&Path) -> Option<u64>) -> Result<Self, reqwest::Error> {
        let client = http_client::builder()
            .connect_timeout(STALL_TIMEOUT)
            .read_timeout(STALL_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            free_disk,
            chunk_bytes: CHUNK_BYTES,
        })
    }

    /// Checks that `remaining` bytes plus the reserve fit on the disk of `dir`. An unknown free
    /// size passes.
    ///
    /// # Errors
    /// Returns [`DownloadError::DiskFull`].
    pub fn preflight(&self, dir: &Path, remaining: u64) -> Result<(), DownloadError> {
        let needed = remaining.saturating_add(DISK_RESERVE_BYTES);
        match (self.free_disk)(dir) {
            Some(free) if free < needed => Err(DownloadError::DiskFull { needed, free }),
            _ => Ok(()),
        }
    }

    /// Downloads `spec`, resuming its part file, until done or until `stop` turns true. The token
    /// goes out as a bearer token; reqwest drops it on a redirect to another host.
    ///
    /// # Errors
    /// See [`DownloadError`].
    pub async fn download(
        &self,
        spec: &FileSpec,
        token: Option<&str>,
        progress: Progress<'_>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Outcome, DownloadError> {
        if spec.dest.exists() {
            return reuse(spec, progress, stop).await;
        }
        if let Some(dir) = spec.dest.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let part = part_path(&spec.dest);
        let file = lock(&part)?;
        // Another process may have finished the file before this one got the lock.
        if spec.dest.exists() {
            drop(file);
            return reuse(spec, progress, stop).await;
        }
        let mut file = tokio::fs::File::from_std(file);
        let mut have = file.metadata().await?.len();
        if spec.size.is_some_and(|size| have > size) {
            file.set_len(0).await?;
            have = 0;
        }
        if have > 0 && spec.size == Some(have) {
            progress(have, spec.size);
        } else if !self
            .fetch_parallel(&mut file, have, spec, token, progress, stop)
            .await?
        {
            let have = file.metadata().await?.len();
            self.fetch(&mut file, have, spec, token, progress, stop)
                .await?;
        }
        // The lock lives in this handle until the rename is done.
        let file = file.into_std().await;
        let _lock = match &spec.sha256 {
            None => file,
            Some(expected) => {
                let (file, actual) = sha256_of(file, stop.clone()).await?;
                if !actual.eq_ignore_ascii_case(expected) {
                    tokio::fs::remove_file(&part).await?;
                    return Err(DownloadError::Checksum);
                }
                file
            }
        };
        tokio::fs::rename(&part, &spec.dest).await?;
        Ok(Outcome::Downloaded)
    }

    /// Fetches ranges side by side and appends them in order, so the part length stays the
    /// resume offset. Returns false when one stream has to do the transfer.
    async fn fetch_parallel(
        &self,
        file: &mut tokio::fs::File,
        mut have: u64,
        spec: &FileSpec,
        token: Option<&str>,
        progress: Progress<'_>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<bool, DownloadError> {
        let Some(size) = spec.size.filter(|size| size - have > self.chunk_bytes) else {
            return Ok(false);
        };
        if let Some(dir) = spec.dest.parent() {
            self.preflight(dir, size - have)?;
        }
        let stride = usize::try_from(self.chunk_bytes).unwrap_or(usize::MAX);
        let requests = (have..size).step_by(stride).map(|start| {
            fetch_chunk(
                self.client.clone(),
                spec.url.clone(),
                token.map(str::to_owned),
                start..size.min(start + self.chunk_bytes),
            )
        });
        let mut chunks = futures_util::stream::iter(requests).buffered(CONNECTIONS);
        file.seek(SeekFrom::Start(have)).await?;
        progress(have, spec.size);
        while let Some(chunk) = stoppable(stop, chunks.next()).await? {
            let Some(chunk) = chunk? else {
                return Ok(false);
            };
            file.write_all(&chunk).await?;
            // A flush ends the pending write, so no write runs after this function returns.
            file.flush().await?;
            have += chunk.len() as u64;
            progress(have, spec.size);
        }
        Ok(true)
    }

    async fn fetch(
        &self,
        file: &mut tokio::fs::File,
        mut have: u64,
        spec: &FileSpec,
        token: Option<&str>,
        progress: Progress<'_>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), DownloadError> {
        let response = loop {
            let mut request = self.client.get(&spec.url);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            if have > 0 {
                request = request.header(RANGE, format!("bytes={have}-"));
            }
            let response = stoppable(stop, request.send()).await??;
            match response.status() {
                StatusCode::PARTIAL_CONTENT => {
                    if range_start(&response) != Some(have) {
                        return Err(DownloadError::BadRange);
                    }
                }
                StatusCode::RANGE_NOT_SATISFIABLE if have > 0 => {
                    if unsatisfied_length(&response) == Some(have) {
                        progress(have, Some(have));
                        return Ok(());
                    }
                    file.set_len(0).await?;
                    have = 0;
                    continue;
                }
                // The server ignored the range and sends the whole file.
                status if status.is_success() => {
                    file.set_len(0).await?;
                    have = 0;
                }
                status => return Err(DownloadError::Status(status)),
            }
            break response;
        };
        let total = spec
            .size
            .or_else(|| Some(have + response.content_length()?));
        if let (Some(total), Some(dir)) = (total, spec.dest.parent()) {
            self.preflight(dir, total.saturating_sub(have))?;
        }
        file.seek(SeekFrom::Start(have)).await?;
        progress(have, total);
        let written = write_body(file, response, have, total, progress, stop).await;
        // A flush ends the pending write, so no write runs after this function returns.
        file.flush().await?;
        let got = written?;
        match total {
            Some(expected) if got != expected => Err(DownloadError::Incomplete { got, expected }),
            _ => Ok(()),
        }
    }
}

/// One range of a file, tried again after a transport error. `None` means the server ignores
/// ranges.
async fn fetch_chunk(
    client: reqwest::Client,
    url: String,
    token: Option<String>,
    range: Range<u64>,
) -> Result<Option<Bytes>, DownloadError> {
    let mut tries = 1;
    loop {
        let result = request_chunk(&client, &url, token.as_deref(), &range).await;
        match result {
            Err(DownloadError::Http(_) | DownloadError::Incomplete { .. })
                if tries < CHUNK_TRIES =>
            {
                tries += 1;
            }
            result => return result,
        }
    }
}

async fn request_chunk(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    range: &Range<u64>,
) -> Result<Option<Bytes>, DownloadError> {
    let mut request = client
        .get(url)
        .header(RANGE, format!("bytes={}-{}", range.start, range.end - 1));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await?;
    match response.status() {
        StatusCode::PARTIAL_CONTENT if range_start(&response) == Some(range.start) => {}
        StatusCode::PARTIAL_CONTENT => return Err(DownloadError::BadRange),
        status if status.is_success() => return Ok(None),
        status => return Err(DownloadError::Status(status)),
    }
    let body = response.bytes().await?;
    let (got, expected) = (body.len() as u64, range.end - range.start);
    if got != expected {
        return Err(DownloadError::Incomplete { got, expected });
    }
    Ok(Some(body))
}

async fn write_body(
    file: &mut tokio::fs::File,
    response: Response,
    mut done: u64,
    total: Option<u64>,
    progress: Progress<'_>,
    stop: &mut watch::Receiver<bool>,
) -> Result<u64, DownloadError> {
    let mut body = response.bytes_stream();
    while let Some(chunk) = stoppable(stop, body.next()).await? {
        let chunk = chunk?;
        file.write_all(&chunk).await?;
        done += chunk.len() as u64;
        progress(done, total);
    }
    Ok(done)
}

/// Runs `future` until it ends or `stop` turns true.
async fn stoppable<F: Future>(
    stop: &mut watch::Receiver<bool>,
    future: F,
) -> Result<F::Output, DownloadError> {
    tokio::select! {
        biased;
        () = async { let _ = stop.wait_for(|stopped| *stopped).await; } => {
            Err(DownloadError::Stopped)
        }
        output = future => Ok(output),
    }
}

/// The path of the unfinished file of `dest`.
pub fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// Opens the part file and takes its exclusive lock.
pub(super) fn lock(part: &Path) -> Result<File, DownloadError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(part)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(DownloadError::Locked),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Bytes of `spec` already on disk.
pub(super) fn bytes_on_disk(spec: &FileSpec) -> u64 {
    std::fs::metadata(&spec.dest)
        .or_else(|_| std::fs::metadata(part_path(&spec.dest)))
        .map_or(0, |found| found.len())
}

/// Accepts the existing destination when it matches the expected hash, or else the size.
async fn reuse(
    spec: &FileSpec,
    progress: Progress<'_>,
    stop: &watch::Receiver<bool>,
) -> Result<Outcome, DownloadError> {
    let file = File::open(&spec.dest)?;
    let length = file.metadata()?.len();
    let same = match &spec.sha256 {
        Some(expected) => sha256_of(file, stop.clone())
            .await?
            .1
            .eq_ignore_ascii_case(expected),
        None => spec.size.is_none_or(|size| size == length),
    };
    if !same {
        return Err(DownloadError::Conflict(spec.dest.clone()));
    }
    progress(length, Some(length));
    Ok(Outcome::Reused)
}

/// Hashes the whole file off the runtime threads and gives the handle back.
async fn sha256_of(
    mut file: File,
    stop: watch::Receiver<bool>,
) -> Result<(File, String), DownloadError> {
    let task = tokio::task::spawn_blocking(move || {
        file.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 1 << 20];
        loop {
            if *stop.borrow() {
                return Err(DownloadError::Stopped);
            }
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok((file, to_hex(&hasher.finalize())))
    });
    task.await.map_err(io::Error::other)?
}

/// The first byte of `Content-Range: bytes <start>-<end>/<length>`.
fn range_start(response: &Response) -> Option<u64> {
    let value = response.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    value
        .strip_prefix("bytes ")?
        .split_once('-')?
        .0
        .parse()
        .ok()
}

/// The file length of `Content-Range: bytes */<length>`.
fn unsatisfied_length(response: &Response) -> Option<u64> {
    let value = response.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    value.strip_prefix("bytes */")?.parse().ok()
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;

    const BODY: &[u8] = b"0123456789";

    pub(in super::super) fn sha(bytes: &[u8]) -> String {
        to_hex(&Sha256::digest(bytes))
    }

    pub(in super::super) fn downloader() -> Downloader {
        Downloader::with_free_disk(|_| Some(u64::MAX)).unwrap()
    }

    /// Answers one request with `head` and `body`, then keeps the connection open or closes it.
    pub(in super::super) async fn raw_server(
        head: &'static str,
        body: &'static [u8],
        hang: bool,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/f", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            if hang {
                std::future::pending::<()>().await;
            }
        });
        url
    }

    async fn server(response: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    fn spec(dir: &Path, url: String) -> FileSpec {
        FileSpec {
            url,
            dest: dir.join("sub").join("model.gguf"),
            size: Some(BODY.len() as u64),
            sha256: Some(sha(BODY).to_uppercase()),
        }
    }

    fn part_with(spec: &FileSpec, bytes: &[u8]) {
        std::fs::create_dir_all(spec.dest.parent().unwrap()).unwrap();
        std::fs::write(part_path(&spec.dest), bytes).unwrap();
    }

    async fn run(spec: &FileSpec) -> Result<Outcome, DownloadError> {
        let (_tx, mut rx) = watch::channel(false);
        downloader().download(spec, None, &|_, _| {}, &mut rx).await
    }

    /// Serves `BODY` by range, and answers `short` requests with a cut body first.
    async fn ranged(short: usize) -> MockServer {
        let left = AtomicUsize::new(short);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(move |request: &Request| {
                let value = request.headers.get("range").unwrap().to_str().unwrap();
                let (start, end) = value["bytes=".len()..].split_once('-').unwrap();
                let start: usize = start.parse().unwrap();
                let mut end = end.parse::<usize>().unwrap() + 1;
                let range = format!("bytes {start}-{}/{}", end - 1, BODY.len());
                if left
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    end -= 1;
                }
                ResponseTemplate::new(206)
                    .insert_header("content-range", range.as_str())
                    .set_body_bytes(&BODY[start..end])
            })
            .mount(&server)
            .await;
        server
    }

    async fn run_chunked(spec: &FileSpec) -> Result<Outcome, DownloadError> {
        let (_tx, mut rx) = watch::channel(false);
        let mut downloader = downloader();
        downloader.chunk_bytes = 3;
        downloader
            .download(spec, Some("secret"), &|_, _| {}, &mut rx)
            .await
    }

    #[tokio::test]
    async fn a_large_file_resumes_in_parallel_ranges_and_retries_a_short_one() {
        let dir = tempfile::tempdir().unwrap();
        let server = ranged(1).await;
        let spec = spec(dir.path(), server.uri());
        part_with(&spec, &BODY[..2]);
        assert_eq!(run_chunked(&spec).await.unwrap(), Outcome::Downloaded);
        assert_eq!(std::fs::read(&spec.dest).unwrap(), BODY);
        let requests = requests(&server).await;
        assert_eq!(requests.len(), 4);
        for request in requests {
            assert_eq!(request.headers["authorization"], "Bearer secret");
        }
    }

    #[tokio::test]
    async fn a_range_that_stays_short_or_fails_ends_the_download() {
        let dir = tempfile::tempdir().unwrap();
        let short = ranged(usize::MAX).await;
        let failed = server(ResponseTemplate::new(404)).await;
        let spec_short = spec(dir.path(), short.uri());
        assert!(matches!(
            run_chunked(&spec_short).await,
            Err(DownloadError::Incomplete { .. })
        ));
        assert!(matches!(
            run_chunked(&spec(dir.path(), failed.uri())).await,
            Err(DownloadError::Status(StatusCode::NOT_FOUND))
        ));
    }

    #[tokio::test]
    async fn a_server_without_ranges_gets_one_stream() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(ResponseTemplate::new(200).set_body_bytes(BODY)).await;
        let spec = spec(dir.path(), server.uri());
        assert_eq!(run_chunked(&spec).await.unwrap(), Outcome::Downloaded);
        assert_eq!(std::fs::read(&spec.dest).unwrap(), BODY);
    }

    async fn requests(server: &MockServer) -> Vec<Request> {
        server.received_requests().await.unwrap()
    }

    #[tokio::test]
    async fn a_fresh_download_is_verified_renamed_and_then_reused() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(ResponseTemplate::new(200).set_body_bytes(BODY)).await;
        let mut spec = spec(dir.path(), server.uri());
        assert_eq!(run(&spec).await.unwrap(), Outcome::Downloaded);
        assert_eq!(std::fs::read(&spec.dest).unwrap(), BODY);
        assert!(!part_path(&spec.dest).exists());
        assert_eq!(run(&spec).await.unwrap(), Outcome::Reused);
        spec.sha256 = None;
        assert_eq!(run(&spec).await.unwrap(), Outcome::Reused);
        spec.size = Some(1);
        assert!(matches!(run(&spec).await, Err(DownloadError::Conflict(_))));
        spec.sha256 = Some(sha(b"other"));
        assert!(matches!(run(&spec).await, Err(DownloadError::Conflict(_))));
        assert_eq!(requests(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_part_file_resumes_with_a_range_and_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        Mock::given(header("range", "bytes=4-"))
            .and(header("authorization", "Bearer tok"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-range", "bytes 4-9/10")
                    .set_body_bytes(&BODY[4..]),
            )
            .mount(&server)
            .await;
        let spec = spec(dir.path(), server.uri());
        part_with(&spec, &BODY[..4]);
        let (_tx, mut rx) = watch::channel(false);
        let outcome = downloader()
            .download(&spec, Some("tok"), &|_, _| {}, &mut rx)
            .await;
        assert_eq!(outcome.unwrap(), Outcome::Downloaded);
        assert_eq!(std::fs::read(&spec.dest).unwrap(), BODY);
    }

    #[tokio::test]
    async fn a_server_that_ignores_the_range_restarts_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(ResponseTemplate::new(200).set_body_bytes(BODY)).await;
        let spec = spec(dir.path(), server.uri());
        part_with(&spec, b"junk");
        run(&spec).await.unwrap();
        assert_eq!(std::fs::read(&spec.dest).unwrap(), BODY);
    }

    #[tokio::test]
    async fn a_wrong_resume_offset_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let response = ResponseTemplate::new(206).insert_header("content-range", "bytes 0-9/10");
        let server = server(response).await;
        let spec = spec(dir.path(), server.uri());
        part_with(&spec, b"0123");
        assert!(matches!(run(&spec).await, Err(DownloadError::BadRange)));
    }

    #[tokio::test]
    async fn an_unsatisfiable_range_keeps_a_complete_part_and_restarts_a_wrong_one() {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        Mock::given(header("range", "bytes=10-"))
            .respond_with(ResponseTemplate::new(416).insert_header("content-range", "bytes */10"))
            .mount(&server)
            .await;
        Mock::given(header("range", "bytes=3-"))
            .respond_with(ResponseTemplate::new(416))
            .mount(&server)
            .await;
        Mock::given(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(BODY))
            .mount(&server)
            .await;
        let mut spec = spec(dir.path(), server.uri());
        spec.size = None;
        part_with(&spec, BODY);
        run(&spec).await.unwrap();
        std::fs::remove_file(&spec.dest).unwrap();
        part_with(&spec, b"012");
        run(&spec).await.unwrap();
        assert_eq!(std::fs::read(&spec.dest).unwrap(), BODY);
    }

    #[tokio::test]
    async fn a_complete_or_oversized_part_needs_no_range() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(ResponseTemplate::new(200).set_body_bytes(BODY)).await;
        let spec = spec(dir.path(), server.uri());
        part_with(&spec, BODY);
        run(&spec).await.unwrap();
        assert!(requests(&server).await.is_empty());
        std::fs::remove_file(&spec.dest).unwrap();
        part_with(&spec, b"0123456789-too-long");
        run(&spec).await.unwrap();
        assert!(!requests(&server).await[0].headers.contains_key("range"));
    }

    #[tokio::test]
    async fn a_bad_checksum_deletes_the_part() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(ResponseTemplate::new(200).set_body_bytes(b"9876543210")).await;
        let spec = spec(dir.path(), server.uri());
        assert!(matches!(run(&spec).await, Err(DownloadError::Checksum)));
        assert!(!part_path(&spec.dest).exists());
        assert!(!spec.dest.exists());
    }

    #[tokio::test]
    async fn errors_of_the_server_the_size_and_the_lock_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let missing = server(ResponseTemplate::new(404)).await;
        let mut spec = spec(dir.path(), missing.uri());
        let error = run(&spec).await.unwrap_err();
        assert!(matches!(
            error,
            DownloadError::Status(StatusCode::NOT_FOUND)
        ));

        let short = server(ResponseTemplate::new(200).set_body_bytes(b"01234")).await;
        spec.url = short.uri();
        let error = run(&spec).await.unwrap_err();
        assert!(matches!(error, DownloadError::Incomplete { got: 5, .. }));

        let held = lock(&part_path(&spec.dest)).unwrap();
        assert!(matches!(run(&spec).await, Err(DownloadError::Locked)));
        drop(held);

        spec.url = "http://127.0.0.1:1/f?secret=1".to_owned();
        let error = run(&spec).await.unwrap_err();
        assert!(matches!(error, DownloadError::Http(_)));
        assert!(!error.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn a_full_disk_stops_before_the_body_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(ResponseTemplate::new(200).set_body_bytes(BODY)).await;
        let spec = spec(dir.path(), server.uri());
        let full = Downloader::with_free_disk(|_| Some(DISK_RESERVE_BYTES + 9)).unwrap();
        let (_tx, mut rx) = watch::channel(false);
        let error = full
            .download(&spec, None, &|_, _| {}, &mut rx)
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::DiskFull { .. }));
        assert!(full.preflight(dir.path(), 9).is_ok());
        let unknown = Downloader::with_free_disk(|_| None).unwrap();
        assert!(unknown.preflight(dir.path(), u64::MAX).is_ok());
        assert!(Downloader::new().is_ok());
    }

    #[tokio::test]
    async fn a_stop_keeps_the_bytes_received_so_far() {
        let dir = tempfile::tempdir().unwrap();
        let url = raw_server(
            "HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n",
            b"0123",
            true,
        )
        .await;
        let spec = spec(dir.path(), url);
        let (tx, mut rx) = watch::channel(false);
        let progress = |done: u64, _: Option<u64>| {
            if done == 4 {
                tx.send_replace(true);
            }
        };
        let error = downloader()
            .download(&spec, None, &progress, &mut rx)
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::Stopped));
        assert_eq!(std::fs::read(part_path(&spec.dest)).unwrap(), b"0123");
    }

    #[tokio::test]
    async fn a_stop_ends_the_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path(), String::new());
        part_with(&spec, BODY);
        let (_tx, mut rx) = watch::channel(true);
        let error = downloader()
            .download(&spec, None, &|_, _| {}, &mut rx)
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::Stopped));
        assert!(part_path(&spec.dest).exists());
    }

    #[tokio::test]
    async fn the_token_does_not_follow_a_redirect_to_another_host() {
        let dir = tempfile::tempdir().unwrap();
        let cdn = server(ResponseTemplate::new(200).set_body_bytes(BODY)).await;
        let redirect = ResponseTemplate::new(302).insert_header("location", cdn.uri().as_str());
        let origin = server(redirect).await;
        let spec = spec(dir.path(), origin.uri());
        let (_tx, mut rx) = watch::channel(false);
        downloader()
            .download(&spec, Some("tok"), &|_, _| {}, &mut rx)
            .await
            .unwrap();
        assert!(
            requests(&origin).await[0]
                .headers
                .contains_key("authorization")
        );
        assert!(
            !requests(&cdn).await[0]
                .headers
                .contains_key("authorization")
        );
    }

    #[test]
    fn every_error_has_a_message() {
        let errors = [
            DownloadError::Stopped,
            DownloadError::Locked,
            DownloadError::DiskFull { needed: 2, free: 1 },
            DownloadError::Checksum,
            DownloadError::Conflict(PathBuf::from("f")),
            DownloadError::Status(StatusCode::NOT_FOUND),
            DownloadError::BadRange,
            DownloadError::Incomplete {
                got: 1,
                expected: 2,
            },
            io::Error::other("disk").into(),
        ];
        assert!(errors.iter().all(|error| !error.to_string().is_empty()));
    }
}
