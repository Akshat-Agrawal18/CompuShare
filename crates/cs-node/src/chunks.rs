//! Model data over `/compushare/2/chunk`.
//!
//! [`ChunkServer`] serves byte ranges of blobs a node holds for manifests it
//! has verified. [`PeerChunkSource`] lets the `cs-models` downloader fetch
//! from peers; every completed blob is still checked against the signed
//! manifest's BLAKE3 hash by the downloader, so a peer can waste time but
//! never inject data.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use cs_models::download::FetchFuture;
use cs_models::{ChunkFetch, ChunkSource, Manifest, ModelStore, SourceError};
use cs_net::{NetHandle, PeerId};
use cs_proto::chunk::{ChunkRequest, ChunkResponse, ChunkTarget};
use cs_proto::{ErrorCode, ErrorMsg, ManifestId};

/// Serves blobs of verified manifests from a store.
#[derive(Debug, Clone)]
pub struct ChunkServer {
    store: Arc<ModelStore>,
    manifests: Arc<RwLock<HashMap<ManifestId, Arc<Manifest>>>>,
}

impl ChunkServer {
    /// A server over `store` with no manifests yet.
    pub fn new(store: Arc<ModelStore>) -> Self {
        Self {
            store,
            manifests: Arc::default(),
        }
    }

    /// Serve blobs of a manifest the caller has verified.
    pub fn add_manifest(&self, m: Manifest) {
        if let Ok(mut g) = self.manifests.write() {
            g.insert(m.id(), Arc::new(m));
        }
    }

    /// Answer one request.
    pub async fn serve(&self, req: &ChunkRequest) -> ChunkResponse {
        let m = self
            .manifests
            .read()
            .ok()
            .and_then(|g| g.get(&req.manifest_id).cloned());
        let Some(m) = m else {
            return ChunkResponse::Error(ErrorMsg::new(ErrorCode::NotFound, "manifest not served"));
        };
        let (hash, size) = match &req.target {
            ChunkTarget::Header => (m.header_blake3, m.header_size),
            ChunkTarget::Tensor(name) => match m.tensor(name) {
                Some(t) => (t.blake3, t.size),
                None => {
                    return ChunkResponse::Error(ErrorMsg::new(
                        ErrorCode::NotFound,
                        "no such tensor",
                    ));
                }
            },
        };
        if !self.store.has_blob(&hash, size) {
            return ChunkResponse::Error(ErrorMsg::new(ErrorCode::NotFound, "blob not held"));
        }
        let store = self.store.clone();
        let (off, len) = (req.offset, req.len);
        let r =
            tokio::task::spawn_blocking(move || store.read_blob_range(&hash, size, off, len)).await;
        match r {
            Ok(Ok(data)) => ChunkResponse::Data(data),
            Ok(Err(cs_models::ModelError::Range)) => {
                ChunkResponse::Error(ErrorMsg::new(ErrorCode::BadRequest, "range outside blob"))
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "reading blob failed");
                ChunkResponse::Error(ErrorMsg::new(ErrorCode::Internal, "read failed"))
            }
            Err(_) => ChunkResponse::Error(ErrorMsg::new(ErrorCode::Internal, "read task failed")),
        }
    }
}

/// Fetches chunks from one peer.
#[derive(Debug, Clone)]
pub struct PeerChunkSource {
    net: NetHandle,
    peer: PeerId,
}

impl PeerChunkSource {
    /// A source for `peer`.
    pub fn new(net: NetHandle, peer: PeerId) -> Self {
        Self { net, peer }
    }
}

impl ChunkSource for PeerChunkSource {
    fn name(&self) -> String {
        format!("peer {}", self.peer)
    }

    fn fetch(&self, req: ChunkFetch) -> FetchFuture<'_> {
        Box::pin(async move {
            let cr = ChunkRequest {
                manifest_id: req.manifest_id,
                target: req.target,
                offset: req.offset,
                len: req.len,
            };
            match self.net.chunk(self.peer, cr.clone()).await {
                Ok(r @ ChunkResponse::Data(_)) if r.matches(&cr) => match r {
                    ChunkResponse::Data(d) => Ok(d),
                    ChunkResponse::Error(_) => Err(SourceError::Misbehaved("unreachable".into())),
                },
                Ok(ChunkResponse::Data(_)) => {
                    Err(SourceError::Misbehaved("wrong chunk length".into()))
                }
                Ok(ChunkResponse::Error(e)) if e.code == ErrorCode::NotFound => {
                    Err(SourceError::NotAvailable(e.message))
                }
                Ok(ChunkResponse::Error(e)) => Err(SourceError::Transient(e.to_string())),
                Err(e) => Err(SourceError::Transient(e.to_string())),
            }
        })
    }
}

/// Serves chunks straight from a local GGUF file (for `models add`, which
/// imports a local model into the store through the verifying downloader).
#[derive(Debug, Clone)]
pub struct LocalFileSource {
    path: std::path::PathBuf,
}

impl LocalFileSource {
    /// A source reading `path`.
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl ChunkSource for LocalFileSource {
    fn name(&self) -> String {
        format!("file {}", self.path.display())
    }

    fn fetch(&self, req: ChunkFetch) -> FetchFuture<'_> {
        let path = self.path.clone();
        Box::pin(async move {
            let r = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                use std::io::{Read, Seek, SeekFrom};
                let mut f = std::fs::File::open(path)?;
                let at = req
                    .target_file_offset
                    .checked_add(req.offset)
                    .ok_or_else(|| std::io::Error::other("offset overflow"))?;
                f.seek(SeekFrom::Start(at))?;
                let mut buf = vec![0u8; req.len as usize];
                f.read_exact(&mut buf)?;
                Ok(buf)
            })
            .await;
            match r {
                Ok(Ok(b)) => Ok(b),
                Ok(Err(e)) => Err(SourceError::NotAvailable(e.to_string())),
                Err(e) => Err(SourceError::Transient(e.to_string())),
            }
        })
    }
}
