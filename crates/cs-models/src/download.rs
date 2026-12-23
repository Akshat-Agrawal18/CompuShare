//! Verified, resumable model downloads from pluggable sources.
//!
//! The [`Downloader`] fetches the header blob and the tensors of a
//! [`TensorSelection`] into a [`ModelStore`]. Sizes and hashes come only from
//! the signed manifest: a source that returns more or fewer bytes than asked
//! for is an error, and every completed blob is checked against its BLAKE3
//! hash before it enters the store. Partial downloads are kept in `tmp/` and
//! resumed on the next attempt.
//!
//! Sources implement [`ChunkSource`]. [`HttpSource`] uses HTTP range
//! requests (reqwest + rustls); `cs-net` adds peers as sources over
//! `/compushare/2/chunk`.

use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{self, StreamExt, TryStreamExt};
use tokio::io::AsyncWriteExt;

use cs_proto::ManifestId;
use cs_proto::chunk::{ChunkTarget, MAX_CHUNK_LEN};

use crate::ModelError;
use crate::manifest::{Manifest, TensorSelection};
use crate::store::ModelStore;

/// One range to fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkFetch {
    /// Manifest the target belongs to.
    pub manifest_id: ManifestId,
    /// Header blob or tensor name.
    pub target: ChunkTarget,
    /// Absolute offset of the target's first byte in the original GGUF.
    pub target_file_offset: u64,
    /// Size of the original GGUF (for validating HTTP `Content-Range`).
    pub file_size: u64,
    /// Offset within the target.
    pub offset: u64,
    /// Bytes wanted (`1..=MAX_CHUNK_LEN`).
    pub len: u32,
}

/// Failure of one fetch from one source.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// Network or protocol failure; another attempt may succeed.
    #[error("{0}")]
    Transient(String),
    /// The source does not have this content.
    #[error("not available: {0}")]
    NotAvailable(String),
    /// The source sent something it should not have (wrong length or range).
    #[error("misbehaving source: {0}")]
    Misbehaved(String),
}

/// Boxed future returned by [`ChunkSource::fetch`].
pub type FetchFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, SourceError>> + Send + 'a>>;

/// Something that can serve byte ranges of a model.
pub trait ChunkSource: Send + Sync + Debug {
    /// Name for logs.
    fn name(&self) -> String;
    /// Fetch exactly `req.len` bytes. Returning a different length is
    /// treated as misbehaviour.
    fn fetch(&self, req: ChunkFetch) -> FetchFuture<'_>;
}

/// Downloader settings.
#[derive(Debug, Clone)]
pub struct DownloadConfig {
    /// Blobs downloaded in parallel.
    pub concurrency: usize,
    /// Bytes per request (clamped to `1..=MAX_CHUNK_LEN`).
    pub chunk_size: u32,
    /// Timeout for one chunk request.
    pub request_timeout: Duration,
    /// Failed attempts tolerated per blob before giving up.
    pub max_attempts: u32,
    /// Delay before retrying, doubled each time up to 16x.
    pub retry_backoff: Duration,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            concurrency: 4,
            chunk_size: MAX_CHUNK_LEN,
            request_timeout: Duration::from_secs(60),
            max_attempts: 8,
            retry_backoff: Duration::from_millis(500),
        }
    }
}

/// Result of a [`Downloader::fetch`] call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchReport {
    /// Blobs that were already present.
    pub already_present: usize,
    /// Blobs downloaded now.
    pub downloaded: usize,
    /// Bytes received from sources.
    pub bytes_received: u64,
}

struct Blob {
    hash: [u8; 32],
    size: u64,
    target: ChunkTarget,
    file_offset: u64,
}

/// Fetches selections of a manifest into a store.
#[derive(Debug, Clone)]
pub struct Downloader {
    store: Arc<ModelStore>,
    sources: Vec<Arc<dyn ChunkSource>>,
    cfg: DownloadConfig,
}

impl Downloader {
    /// New downloader. At least one source is required.
    pub fn new(
        store: Arc<ModelStore>,
        sources: Vec<Arc<dyn ChunkSource>>,
        cfg: DownloadConfig,
    ) -> Result<Self, ModelError> {
        if sources.is_empty() {
            return Err(ModelError::Download("no sources".into()));
        }
        Ok(Self {
            store,
            sources,
            cfg,
        })
    }

    /// Ensure the header blob and every tensor of `sel` are in the store.
    /// The manifest must already be verified by the caller.
    pub async fn fetch(
        &self,
        manifest: &Manifest,
        sel: &TensorSelection,
    ) -> Result<FetchReport, ModelError> {
        let id = manifest.id();
        let mut blobs = vec![Blob {
            hash: manifest.header_blake3,
            size: manifest.header_size,
            target: ChunkTarget::Header,
            file_offset: 0,
        }];
        for t in manifest.select(sel)? {
            if blobs.iter().any(|b| b.hash == t.blake3) {
                continue; // identical content already scheduled
            }
            blobs.push(Blob {
                hash: t.blake3,
                size: t.size,
                target: ChunkTarget::Tensor(t.name.clone()),
                file_offset: t.offset,
            });
        }
        let concurrency = self.cfg.concurrency.max(1);
        let results: Vec<(bool, u64)> = stream::iter(blobs.into_iter().enumerate())
            .map(|(i, b)| self.fetch_blob(id, manifest.file_size, b, i))
            .buffer_unordered(concurrency)
            .try_collect()
            .await?;
        let mut rep = FetchReport::default();
        for (fetched, bytes) in results {
            if fetched {
                rep.downloaded += 1;
            } else {
                rep.already_present += 1;
            }
            rep.bytes_received += bytes;
        }
        Ok(rep)
    }

    async fn fetch_blob(
        &self,
        id: ManifestId,
        file_size: u64,
        b: Blob,
        seed: usize,
    ) -> Result<(bool, u64), ModelError> {
        if self.store.has_blob(&b.hash, b.size) {
            return Ok((false, 0));
        }
        let partial = self.store.partial_path(&b.hash);
        let chunk = self.cfg.chunk_size.clamp(1, MAX_CHUNK_LEN);
        let mut attempts = 0u32;
        // At least two rounds: the first may only reveal a poisoned partial,
        // and every source must still get a clean try after that.
        let round = u32::try_from(self.sources.len()).unwrap_or(u32::MAX);
        let budget = self.cfg.max_attempts.max(round.saturating_mul(2));
        // Set after a hash mismatch: from then on a failed source's bytes are
        // dropped, so it cannot keep poisoning what the next one resumes.
        let mut poisoned = false;
        let mut src_idx = seed % self.sources.len();
        let mut received = 0u64;
        loop {
            match self
                .download_into(&partial, id, file_size, &b, chunk, src_idx, &mut received)
                .await
            {
                Ok(()) => {
                    let store = self.store.clone();
                    let (hash, size) = (b.hash, b.size);
                    let commit =
                        tokio::task::spawn_blocking(move || store.commit_partial(&hash, size))
                            .await
                            .map_err(|e| ModelError::Download(format!("hash task failed: {e}")))?;
                    match commit {
                        Ok(()) => {
                            tracing::debug!(target = ?b.target, size = b.size, "blob verified");
                            return Ok((true, received));
                        }
                        Err(ModelError::HashMismatch(h)) => {
                            tracing::warn!(target = ?b.target, source = %self.sources[src_idx].name(), "hash mismatch; discarding partial download");
                            attempts += 1;
                            poisoned = true;
                            if attempts >= budget {
                                return Err(ModelError::HashMismatch(h));
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => {
                    attempts += 1;
                    tracing::warn!(target = ?b.target, source = %self.sources[src_idx].name(), attempt = attempts, error = %e, "chunk fetch failed");
                    if attempts >= budget {
                        return Err(ModelError::Download(format!(
                            "{:?}: giving up after {attempts} attempts: {e}",
                            b.target
                        )));
                    }
                    if poisoned {
                        // Missing is fine: the next pass recreates it.
                        let _ = tokio::fs::remove_file(&partial).await;
                    }
                    // A source lacking the blob only costs a wait once a round.
                    if !matches!(e, SourceError::NotAvailable(_)) || attempts.is_multiple_of(round)
                    {
                        let shift = (attempts - 1).min(4);
                        tokio::time::sleep(self.cfg.retry_backoff * (1u32 << shift)).await;
                    }
                }
            }
            src_idx = (src_idx + 1) % self.sources.len();
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_into(
        &self,
        partial: &std::path::Path,
        id: ManifestId,
        file_size: u64,
        b: &Blob,
        chunk: u32,
        src_idx: usize,
        received: &mut u64,
    ) -> Result<(), SourceError> {
        let io = |e: std::io::Error| SourceError::Transient(format!("local I/O: {e}"));
        let mut f = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(partial)
            .await
            .map_err(io)?;
        let mut have = f.metadata().await.map_err(io)?.len();
        if have > b.size {
            f.set_len(0).await.map_err(io)?;
            have = 0;
        }
        let src = &self.sources[src_idx];
        while have < b.size {
            let len = u32::try_from((b.size - have).min(u64::from(chunk))).unwrap_or(chunk);
            let req = ChunkFetch {
                manifest_id: id,
                target: b.target.clone(),
                target_file_offset: b.file_offset,
                file_size,
                offset: have,
                len,
            };
            let data = tokio::time::timeout(self.cfg.request_timeout, src.fetch(req))
                .await
                .map_err(|_| SourceError::Transient("request timed out".into()))??;
            if data.len() != len as usize {
                return Err(SourceError::Misbehaved(format!(
                    "asked for {len} bytes, got {}",
                    data.len()
                )));
            }
            f.write_all(&data).await.map_err(io)?;
            // tokio writes in the background: wait, so a later error cannot
            // leave the resume length behind the file.
            f.flush().await.map_err(io)?;
            have += u64::from(len);
            *received += u64::from(len);
        }
        f.sync_all().await.map_err(io)?;
        Ok(())
    }
}

/// HTTP(S) source using range requests against the manifest's source URL
/// (or a mirror of the same file).
#[derive(Debug, Clone)]
pub struct HttpSource {
    client: reqwest::Client,
    url: reqwest::Url,
}

impl HttpSource {
    /// Source for `url`. Only `https` is accepted unless `allow_http` is set
    /// (for local mirrors and tests). Redirects are followed (at most 5) but
    /// never from https to http.
    pub fn new(url: &str, request_timeout: Duration, allow_http: bool) -> Result<Self, ModelError> {
        let url =
            reqwest::Url::parse(url).map_err(|e| ModelError::Download(format!("bad URL: {e}")))?;
        match url.scheme() {
            "https" => {}
            "http" if allow_http => {}
            s => return Err(ModelError::Download(format!("URL scheme {s} not allowed"))),
        }
        let redirect = reqwest::redirect::Policy::custom(|a| {
            let downgrade =
                a.previous().iter().any(|u| u.scheme() == "https") && a.url().scheme() != "https";
            if downgrade {
                a.error("refusing redirect from https to http")
            } else if a.previous().len() >= 5 {
                a.error("too many redirects")
            } else {
                a.follow()
            }
        });
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(request_timeout)
            .redirect(redirect)
            .user_agent(concat!("compushare/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ModelError::Download(format!("HTTP client: {e}")))?;
        Ok(Self { client, url })
    }

    async fn get(&self, req: ChunkFetch) -> Result<Vec<u8>, SourceError> {
        let start = req
            .target_file_offset
            .checked_add(req.offset)
            .ok_or_else(|| SourceError::Misbehaved("offset overflow".into()))?;
        let end = start + u64::from(req.len) - 1;
        if end >= req.file_size {
            return Err(SourceError::NotAvailable("range past end of file".into()));
        }
        let resp = self
            .client
            .get(self.url.clone())
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|e| SourceError::Transient(format!("request: {e}")))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
            return Err(SourceError::NotAvailable(format!("HTTP {status}")));
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(if status.is_success() {
                SourceError::Misbehaved(format!("HTTP {status} instead of 206 (range ignored)"))
            } else {
                SourceError::Transient(format!("HTTP {status}"))
            });
        }
        let cr = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| SourceError::Misbehaved("206 without Content-Range".into()))?;
        let expect = format!("bytes {start}-{end}/");
        let total = cr
            .strip_prefix(&expect)
            .ok_or_else(|| SourceError::Misbehaved(format!("unexpected Content-Range {cr}")))?;
        if total != "*" && total != req.file_size.to_string() {
            return Err(SourceError::Misbehaved(format!(
                "file size {total} differs from manifest"
            )));
        }
        let want = req.len as usize;
        let mut out = Vec::with_capacity(want);
        let mut resp = resp;
        while let Some(c) = resp
            .chunk()
            .await
            .map_err(|e| SourceError::Transient(format!("body: {e}")))?
        {
            if out.len() + c.len() > want {
                return Err(SourceError::Misbehaved(
                    "response longer than requested".into(),
                ));
            }
            out.extend_from_slice(&c);
        }
        if out.len() != want {
            return Err(SourceError::Transient(format!(
                "short body: {} of {want} bytes",
                out.len()
            )));
        }
        Ok(out)
    }
}

impl ChunkSource for HttpSource {
    fn name(&self) -> String {
        let host = self.url.host_str().unwrap_or("?");
        format!("http:{host}")
    }

    fn fetch(&self, req: ChunkFetch) -> FetchFuture<'_> {
        Box::pin(self.get(req))
    }
}
