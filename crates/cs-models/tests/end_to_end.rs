//! Manifest building and signing, verified downloads over HTTP and from a
//! custom source, resume, fault handling, and slice GGUF assembly.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Fault, serve, tiny_llama};
use cs_identity::Keypair;
use cs_models::gguf;
use cs_models::{
    ChunkFetch, ChunkSource, DownloadConfig, Downloader, Manifest, ModelError, ModelSource,
    ModelStore, PublisherKeyring, SignedManifest, SourceError, TensorSelection, build_manifest,
    download::FetchFuture,
};
use cs_proto::LayerRange;
use cs_proto::chunk::ChunkTarget;
use cs_proto::{Decode, Encode};

struct Fixture {
    _dir: tempfile::TempDir,
    file: Arc<Vec<u8>>,
    manifest: Manifest,
    store: Arc<ModelStore>,
}

fn fixture(n_layer: u32) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let file = tiny_llama(n_layer);
    let p = dir.path().join("model.gguf");
    std::fs::write(&p, &file).unwrap();
    let manifest = build_manifest(
        &p,
        "tiny",
        ModelSource {
            url: "https://example.invalid/model.gguf".into(),
            revision: "r1".into(),
        },
    )
    .unwrap();
    let store = Arc::new(ModelStore::open(dir.path().join("data")).unwrap());
    Fixture {
        _dir: dir,
        file: Arc::new(file),
        manifest,
        store,
    }
}

fn cfg() -> DownloadConfig {
    DownloadConfig {
        concurrency: 3,
        chunk_size: 100, // many chunks per tensor
        request_timeout: Duration::from_secs(5),
        max_attempts: 3,
        retry_backoff: Duration::from_millis(1),
    }
}

fn http(url: &str) -> Arc<dyn ChunkSource> {
    Arc::new(cs_models::HttpSource::new(url, Duration::from_secs(5), true).unwrap())
}

fn blocks(a: u32, b: u32) -> TensorSelection {
    TensorSelection::Blocks(LayerRange::new(a, b).unwrap())
}

#[test]
fn manifest_has_expected_contents() {
    let f = fixture(4);
    let m = &f.manifest;
    assert_eq!(m.arch.arch, "llama");
    assert_eq!(m.arch.n_layer, 4);
    assert_eq!(m.arch.n_embd, 64);
    assert_eq!(m.arch.n_head_kv, 2);
    assert_eq!(m.arch.n_vocab, 32);
    assert_eq!(m.file_size, f.file.len() as u64);
    assert_eq!(m.tensors.len(), 2 + 4 * 3 + 2);
    for t in &m.tensors {
        let bytes = &f.file[t.offset as usize..(t.offset + t.size) as usize];
        assert_eq!(blake3::hash(bytes).as_bytes(), &t.blake3, "{}", t.name);
    }
    assert_eq!(
        blake3::hash(&f.file[..m.header_size as usize]).as_bytes(),
        &m.header_blake3
    );
}

#[test]
fn signed_manifest_verifies_only_for_trusted_untampered() {
    let f = fixture(2);
    let publisher = Keypair::generate().unwrap();
    let signed = f.manifest.clone().sign(&publisher).unwrap();
    let bytes = signed.to_bytes();
    let back = SignedManifest::decode_bytes(&bytes).unwrap();
    assert_eq!(back.to_bytes(), bytes);

    let mut ring = PublisherKeyring::new();
    assert!(matches!(
        back.verify(&ring),
        Err(ModelError::UntrustedPublisher(_))
    ));
    ring.add("me", publisher.public_key());
    let (id, m) = back.verify(&ring).unwrap();
    assert_eq!(id, f.manifest.id());
    assert_eq!(m, &f.manifest);

    // Change one tensor hash byte: either decode or signature fails.
    let mut tampered = f.manifest.clone();
    tampered.tensors[3].blake3[0] ^= 1;
    let mut tb = tampered.to_bytes();
    tb.extend_from_slice(&bytes[bytes.len() - 96..]);
    let t = SignedManifest::decode_bytes(&tb).unwrap();
    assert!(matches!(t.verify(&ring), Err(ModelError::BadSignature)));
    assert_ne!(tampered.id(), f.manifest.id());
}

#[test]
fn manifest_decode_rejects_inconsistent_layouts() {
    let f = fixture(2);
    let mut m = f.manifest.clone();
    m.tensors[1].size += 1;
    assert!(Manifest::from_bytes(&m.to_bytes()).is_err());
    let mut m = f.manifest.clone();
    m.tensors.swap(1, 2);
    assert!(Manifest::from_bytes(&m.to_bytes()).is_err());
    let mut m = f.manifest.clone();
    m.file_size = m.tensors.last().unwrap().offset;
    assert!(Manifest::from_bytes(&m.to_bytes()).is_err());
    let m = f.manifest.clone();
    assert_eq!(Manifest::from_bytes(&m.to_bytes()).unwrap(), m);
}

#[test]
fn selection_rules() {
    let f = fixture(4);
    let names = |s: &TensorSelection| -> Vec<String> {
        f.manifest
            .select(s)
            .unwrap()
            .iter()
            .map(|t| t.name.clone())
            .collect()
    };
    let b = names(&blocks(1, 3));
    assert!(b.contains(&"rope_freqs.weight".to_string()));
    assert_eq!(b.iter().filter(|n| n.starts_with("blk.1.")).count(), 3);
    assert_eq!(b.iter().filter(|n| n.starts_with("blk.2.")).count(), 3);
    assert_eq!(b.len(), 7);
    let h = names(&TensorSelection::Head);
    assert_eq!(
        h,
        vec![
            "token_embd.weight",
            "rope_freqs.weight",
            "output_norm.weight",
            "output.weight"
        ]
    );
    assert!(f.manifest.select(&blocks(2, 5)).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_download_then_slice_is_valid_gguf() {
    let f = fixture(4);
    let srv = serve(f.file.clone(), Fault::None).await;
    let d = Downloader::new(f.store.clone(), vec![http(&srv.url())], cfg()).unwrap();
    let sel = blocks(1, 3);
    let rep = d.fetch(&f.manifest, &sel).await.unwrap();
    assert_eq!(rep.downloaded, 8); // header + 7 tensors
    assert!(f.store.has_selection(&f.manifest, &sel).unwrap());
    // Second run downloads nothing.
    let rep2 = d.fetch(&f.manifest, &sel).await.unwrap();
    assert_eq!(rep2.downloaded, 0);
    assert_eq!(rep2.bytes_received, 0);

    let path = f.store.build_slice(&f.manifest, &sel).unwrap();
    let slice = std::fs::read(&path).unwrap();
    let orig = gguf::parse(&f.file, Some(f.file.len() as u64)).unwrap();
    let g = gguf::parse(&slice, Some(slice.len() as u64)).unwrap();
    assert_eq!(g.kv, orig.kv, "metadata is copied unchanged");
    assert_eq!(g.alignment, orig.alignment);
    assert_eq!(g.tensors.len(), 7);
    assert_eq!(slice.len() as u64 % u64::from(g.alignment), 0);
    for t in &g.tensors {
        assert_eq!(t.offset % u64::from(g.alignment), 0);
        let o = orig.tensors.iter().find(|o| o.name == t.name).unwrap();
        assert_eq!(
            (o.ggml_type, &o.dims, o.size),
            (t.ggml_type, &t.dims, t.size)
        );
        let a = &slice[(g.data_offset + t.offset) as usize..][..t.size as usize];
        let b = &f.file[(orig.data_offset + o.offset) as usize..][..o.size as usize];
        assert_eq!(a, b, "{}", t.name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_slice() {
    let f = fixture(2);
    let srv = serve(f.file.clone(), Fault::None).await;
    let d = Downloader::new(f.store.clone(), vec![http(&srv.url())], cfg()).unwrap();
    d.fetch(&f.manifest, &TensorSelection::Head).await.unwrap();
    let p = f
        .store
        .build_slice(&f.manifest, &TensorSelection::Head)
        .unwrap();
    let s = std::fs::read(p).unwrap();
    let g = gguf::parse(&s, Some(s.len() as u64)).unwrap();
    assert_eq!(g.tensors.len(), 4);
}

async fn expect_failure(fault: Fault) -> ModelError {
    let f = fixture(1);
    let srv = serve(f.file.clone(), fault).await;
    let d = Downloader::new(f.store.clone(), vec![http(&srv.url())], cfg()).unwrap();
    let e = d.fetch(&f.manifest, &blocks(0, 1)).await.unwrap_err();
    assert!(
        !f.store
            .has_blob(&f.manifest.header_blake3, f.manifest.header_size)
    );
    e
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn misbehaving_servers_are_rejected() {
    assert!(matches!(
        expect_failure(Fault::IgnoreRange).await,
        ModelError::Download(_)
    ));
    assert!(matches!(
        expect_failure(Fault::ExtraByte).await,
        ModelError::Download(_)
    ));
    assert!(matches!(
        expect_failure(Fault::WrongTotal).await,
        ModelError::Download(_)
    ));
    assert!(matches!(
        expect_failure(Fault::Corrupt).await,
        ModelError::HashMismatch(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_errors_are_retried() {
    let f = fixture(1);
    let srv = serve(f.file.clone(), Fault::FailFirst(2)).await;
    let d = Downloader::new(f.store.clone(), vec![http(&srv.url())], cfg()).unwrap();
    d.fetch(&f.manifest, &blocks(0, 1)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_source_falls_back_to_good_source() {
    let f = fixture(2);
    let bad = serve(f.file.clone(), Fault::Corrupt).await;
    let good = serve(f.file.clone(), Fault::None).await;
    let mut c = cfg();
    c.concurrency = 1;
    let d = Downloader::new(
        f.store.clone(),
        vec![http(&bad.url()), http(&good.url())],
        c,
    )
    .unwrap();
    d.fetch(&f.manifest, &blocks(0, 2)).await.unwrap();
    assert!(f.store.has_selection(&f.manifest, &blocks(0, 2)).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_download_is_resumed() {
    let f = fixture(1);
    let t = f.manifest.tensor("blk.0.attn_q.weight").unwrap().clone();
    let half = (t.size / 2) as usize;
    std::fs::write(
        f.store.partial_path(&t.blake3),
        &f.file[t.offset as usize..t.offset as usize + half],
    )
    .unwrap();
    let srv = serve(f.file.clone(), Fault::None).await;
    let d = Downloader::new(f.store.clone(), vec![http(&srv.url())], cfg()).unwrap();
    let rep = d.fetch(&f.manifest, &blocks(0, 1)).await.unwrap();
    let full: u64 = f.manifest.header_size
        + f.manifest
            .select(&blocks(0, 1))
            .unwrap()
            .iter()
            .map(|t| t.size)
            .sum::<u64>();
    assert_eq!(rep.bytes_received, full - half as u64);
    f.store.verify_blob(&t.blake3, t.size).unwrap();
}

/// A peer-like source serving from memory by target name.
#[derive(Debug)]
struct MemSource {
    file: Arc<Vec<u8>>,
    manifest: Manifest,
}

impl ChunkSource for MemSource {
    fn name(&self) -> String {
        "mem".into()
    }
    fn fetch(&self, req: ChunkFetch) -> FetchFuture<'_> {
        Box::pin(async move {
            let base = match &req.target {
                ChunkTarget::Header => 0,
                ChunkTarget::Tensor(n) => {
                    self.manifest
                        .tensor(n)
                        .ok_or_else(|| SourceError::NotAvailable(n.clone()))?
                        .offset
                }
            };
            assert_eq!(base, req.target_file_offset);
            let s = (base + req.offset) as usize;
            Ok(self.file[s..s + req.len as usize].to_vec())
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_chunk_source() {
    let f = fixture(3);
    let src: Arc<dyn ChunkSource> = Arc::new(MemSource {
        file: f.file.clone(),
        manifest: f.manifest.clone(),
    });
    let d = Downloader::new(f.store.clone(), vec![src], cfg()).unwrap();
    d.fetch(&f.manifest, &blocks(0, 3)).await.unwrap();
    let p = f.store.build_slice(&f.manifest, &blocks(0, 3)).unwrap();
    let s = std::fs::read(p).unwrap();
    assert_eq!(
        gguf::parse(&s, Some(s.len() as u64)).unwrap().tensors.len(),
        10
    );
}

/// Answers each blob's first request with zeros, then fails.
#[derive(Debug, Default)]
struct PoisonSource(std::sync::Mutex<std::collections::HashSet<u64>>);

impl ChunkSource for PoisonSource {
    fn name(&self) -> String {
        "poison".into()
    }
    fn fetch(&self, req: ChunkFetch) -> FetchFuture<'_> {
        let first = req.offset == 0 && self.0.lock().unwrap().insert(req.target_file_offset);
        Box::pin(async move {
            if first {
                Ok(vec![0; req.len as usize])
            } else {
                Err(SourceError::Transient("gone".into()))
            }
        })
    }
}

/// Has nothing.
#[derive(Debug)]
struct EmptySource;

impl ChunkSource for EmptySource {
    fn name(&self) -> String {
        "empty".into()
    }
    fn fetch(&self, _: ChunkFetch) -> FetchFuture<'_> {
        Box::pin(async { Err(SourceError::NotAvailable("no".into())) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn useless_sources_cannot_block_a_good_one() {
    let f = fixture(1);
    let good: Arc<dyn ChunkSource> = Arc::new(MemSource {
        file: f.file.clone(),
        manifest: f.manifest.clone(),
    });
    let mut sources: Vec<Arc<dyn ChunkSource>> = vec![Arc::new(PoisonSource::default())];
    sources.extend((0..4).map(|_| Arc::new(EmptySource) as Arc<dyn ChunkSource>));
    sources.push(good);
    let mut c = cfg(); // max_attempts 3, fewer than the sources
    c.concurrency = 1;
    let d = Downloader::new(f.store.clone(), sources, c).unwrap();
    d.fetch(&f.manifest, &blocks(0, 1)).await.unwrap();
}

#[test]
fn store_rejects_wrong_hash_and_serves_ranges() {
    let f = fixture(1);
    let h = *blake3::hash(b"hello").as_bytes();
    assert!(matches!(
        f.store.put_blob(&h, b"hellp"),
        Err(ModelError::HashMismatch(_))
    ));
    f.store.put_blob(&h, b"hello").unwrap();
    assert!(f.store.has_blob(&h, 5));
    assert_eq!(f.store.read_blob_range(&h, 5, 1, 3).unwrap(), b"ell");
    assert!(matches!(
        f.store.read_blob_range(&h, 5, 3, 3),
        Err(ModelError::Range)
    ));
}

#[test]
fn slice_build_detects_corrupted_blob() {
    let f = fixture(1);
    let m = &f.manifest;
    f.store
        .put_blob(&m.header_blake3, &f.file[..m.header_size as usize])
        .unwrap();
    for t in m.select(&blocks(0, 1)).unwrap() {
        f.store
            .put_blob(&t.blake3, &f.file[t.offset as usize..][..t.size as usize])
            .unwrap();
    }
    let t = m.tensor("blk.0.ffn_down.weight").unwrap();
    let p = f.store.blob_path(&t.blake3);
    let mut b = std::fs::read(&p).unwrap();
    b[0] ^= 1;
    std::fs::write(&p, b).unwrap();
    assert!(matches!(
        f.store.build_slice(m, &blocks(0, 1)),
        Err(ModelError::HashMismatch(_))
    ));
    assert!(!f.store.slice_path(&m.id(), &blocks(0, 1)).exists());
}

#[test]
fn manifest_store_round_trip() {
    let f = fixture(1);
    let k = Keypair::generate().unwrap();
    let s = f.manifest.clone().sign(&k).unwrap();
    f.store.save_manifest(&s).unwrap();
    assert_eq!(f.store.load_manifest(&f.manifest.id()).unwrap(), s);
}
