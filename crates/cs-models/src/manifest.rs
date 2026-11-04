//! Signed model manifests.
//!
//! A manifest pins one GGUF file: its header blob and every tensor, each
//! with its BLAKE3 hash. Publishers sign the canonical binary encoding below
//! under the `compushare/manifest/v1` context; the manifest id is
//! `BLAKE3-derive_key("compushare manifest-id v1", encoding)` and is what
//! peers name in announce records and chunk requests.
//!
//! Encoding (all integers little-endian, strings `u32 len` + UTF-8):
//!
//! ```text
//! u8   version = 1
//! str  name                (<= 128)
//! str  arch                (<= 64)
//! u32  n_layer, n_embd, n_head, n_head_kv, n_ff, n_vocab, n_ctx_train
//! str  source_url          (<= 2048)
//! str  source_revision     (<= 256)
//! u64  file_size
//! u32  gguf_version
//! u32  alignment
//! u64  header_size
//! [32] header_blake3
//! u32  n_tensors           (<= 65536)
//! n_tensors x {
//!   str  name              (<= 63)
//!   u32  ggml_type
//!   u8   n_dims            (1..=4)
//!   n_dims x u64 dim
//!   u64  offset            (absolute file offset)
//!   u64  size
//!   [32] blake3
//! }
//! ```
//!
//! Tensors are listed in ascending offset order and must not overlap, must
//! start at or after `header_size`, be aligned relative to it, end within
//! `file_size`, and have the size implied by their type and shape.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use cs_identity::{Keypair, PublicKey};
use cs_proto::sig::{MANIFEST_CONTEXT, SIGNATURE_LEN};
use cs_proto::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};
use cs_proto::{LayerRange, ManifestId};

use crate::ModelError;
use crate::gguf::{self, GgmlType, Value};
use crate::keyring::PublisherKeyring;

/// Largest encoded manifest accepted.
pub const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_NAME: usize = 128;
const MAX_ARCH: usize = 64;
const MAX_URL: usize = 2048;
const MAX_REVISION: usize = 256;
const MAX_TENSORS: usize = 65_536;

/// Architecture hyperparameters needed to route and run the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchParams {
    /// `general.architecture`, e.g. `llama`.
    pub arch: String,
    /// Number of transformer blocks.
    pub n_layer: u32,
    /// Hidden size.
    pub n_embd: u32,
    /// Attention heads.
    pub n_head: u32,
    /// Key/value heads.
    pub n_head_kv: u32,
    /// Feed-forward width.
    pub n_ff: u32,
    /// Vocabulary size.
    pub n_vocab: u32,
    /// Training context length.
    pub n_ctx_train: u32,
}

/// Where the GGUF can be fetched over HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSource {
    /// URL of the GGUF file (supports HTTP range requests).
    pub url: String,
    /// Upstream revision (e.g. a git commit of the model repo).
    pub revision: String,
}

/// One tensor of the original file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TensorEntry {
    /// Tensor name.
    pub name: String,
    /// ggml element type.
    pub ggml_type: GgmlType,
    /// Dimensions, innermost first.
    pub shape: Vec<u64>,
    /// Absolute offset in the original file.
    pub offset: u64,
    /// Bytes.
    pub size: u64,
    /// BLAKE3 of the data.
    pub blake3: [u8; 32],
}

/// A model manifest body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Display name.
    pub name: String,
    /// Hyperparameters.
    pub arch: ArchParams,
    /// Upstream location.
    pub source: ModelSource,
    /// Size of the original GGUF.
    pub file_size: u64,
    /// GGUF version of the original.
    pub gguf_version: u32,
    /// Data alignment of the original.
    pub alignment: u32,
    /// Length of the header blob (bytes before the data section).
    pub header_size: u64,
    /// BLAKE3 of the header blob.
    pub header_blake3: [u8; 32],
    /// Tensors in ascending offset order.
    pub tensors: Vec<TensorEntry>,
}

/// Which tensors a node needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TensorSelection {
    /// Blocks `blk.{i}.*` for `i` in the range, plus `rope_freqs.*`.
    Blocks(LayerRange),
    /// Embedding, output norm, output projection and `rope_freqs.*`.
    Head,
}

impl TensorSelection {
    /// Short stable label, used in file names.
    pub fn label(&self) -> String {
        match self {
            TensorSelection::Blocks(r) => format!("blk{}-{}", r.start(), r.end()),
            TensorSelection::Head => "head".into(),
        }
    }
}

/// Parse the block index from `blk.{i}.…`.
pub fn block_index(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("blk.")?;
    let (num, tail) = rest.split_once('.')?;
    if tail.is_empty() || num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if num.len() > 1 && num.starts_with('0') {
        return None;
    }
    num.parse().ok()
}

fn is_head_tensor(name: &str) -> bool {
    ["token_embd.", "output_norm.", "output.", "rope_freqs."]
        .iter()
        .any(|p| name.starts_with(p))
}

impl Manifest {
    /// Content id of this manifest.
    pub fn id(&self) -> ManifestId {
        let mut h = blake3::Hasher::new_derive_key("compushare manifest-id v1");
        h.update(&self.to_bytes());
        ManifestId(*h.finalize().as_bytes())
    }

    /// Find a tensor by name.
    pub fn tensor(&self, name: &str) -> Option<&TensorEntry> {
        self.tensors.iter().find(|t| t.name == name)
    }

    /// Tensors for a selection, in file order. Fails if the range exceeds
    /// the model or if any selected block has no tensors.
    pub fn select(&self, sel: &TensorSelection) -> Result<Vec<&TensorEntry>, ModelError> {
        match sel {
            TensorSelection::Head => {
                let v: Vec<_> = self
                    .tensors
                    .iter()
                    .filter(|t| is_head_tensor(&t.name))
                    .collect();
                if !v.iter().any(|t| t.name.starts_with("token_embd.")) {
                    return Err(ModelError::Selection(
                        "model has no token_embd tensor".into(),
                    ));
                }
                Ok(v)
            }
            TensorSelection::Blocks(r) => {
                if r.end() > self.arch.n_layer {
                    return Err(ModelError::Selection(format!(
                        "layers {}..{} exceed n_layer {}",
                        r.start(),
                        r.end(),
                        self.arch.n_layer
                    )));
                }
                let v: Vec<_> = self
                    .tensors
                    .iter()
                    .filter(|t| {
                        block_index(&t.name).is_some_and(|i| r.contains(i))
                            || t.name.starts_with("rope_freqs.")
                    })
                    .collect();
                for l in r.start()..r.end() {
                    if !v.iter().any(|t| block_index(&t.name) == Some(l)) {
                        return Err(ModelError::Selection(format!("block {l} has no tensors")));
                    }
                }
                Ok(v)
            }
        }
    }

    fn validate(&self) -> Result<(), &'static str> {
        let a = &self.arch;
        if a.n_layer == 0 || a.n_layer > cs_proto::types::MAX_LAYERS {
            return Err("n_layer out of range");
        }
        if a.n_embd == 0
            || a.n_embd > cs_proto::tensor::MAX_N_EMBD
            || a.n_head == 0
            || a.n_vocab == 0
        {
            return Err("hyperparameter out of range");
        }
        if self.alignment == 0 || !self.alignment.is_power_of_two() {
            return Err("alignment must be a power of two");
        }
        if self.header_size < 24 || self.header_size > self.file_size {
            return Err("header_size out of range");
        }
        if !self.header_size.is_multiple_of(u64::from(self.alignment)) {
            return Err("header_size not aligned");
        }
        let mut names = HashSet::new();
        let mut prev_end = self.header_size;
        for t in &self.tensors {
            if t.name.is_empty() || t.name.len() > gguf::MAX_TENSOR_NAME {
                return Err("bad tensor name");
            }
            if !names.insert(t.name.as_str()) {
                return Err("duplicate tensor name");
            }
            if t.shape.is_empty() || t.shape.len() > gguf::MAX_DIMS || t.shape.contains(&0) {
                return Err("bad tensor shape");
            }
            if t.ggml_type.nbytes(&t.shape) != Some(t.size) || t.size == 0 {
                return Err("tensor size does not match type and shape");
            }
            if t.offset < prev_end {
                return Err("tensors out of order or overlapping");
            }
            if !(t.offset - self.header_size).is_multiple_of(u64::from(self.alignment)) {
                return Err("tensor not aligned");
            }
            let end = t.offset.checked_add(t.size).ok_or("tensor overflow")?;
            if end > self.file_size {
                return Err("tensor past end of file");
            }
            prev_end = end;
        }
        Ok(())
    }

    /// Sign with a publisher key.
    pub fn sign(self, publisher: &Keypair) -> Result<SignedManifest, ModelError> {
        self.validate()
            .map_err(|e| ModelError::Manifest(e.into()))?;
        let signature = publisher.sign(MANIFEST_CONTEXT, &self.to_bytes());
        Ok(SignedManifest {
            manifest: self,
            publisher: publisher.public_key(),
            signature,
        })
    }
}

impl Encode for Manifest {
    fn encode(&self, w: &mut Writer) {
        let a = &self.arch;
        w.u8(1).str(&self.name).str(&a.arch);
        w.u32(a.n_layer)
            .u32(a.n_embd)
            .u32(a.n_head)
            .u32(a.n_head_kv)
            .u32(a.n_ff)
            .u32(a.n_vocab)
            .u32(a.n_ctx_train);
        w.str(&self.source.url).str(&self.source.revision);
        w.u64(self.file_size)
            .u32(self.gguf_version)
            .u32(self.alignment)
            .u64(self.header_size)
            .raw(&self.header_blake3);
        w.count(self.tensors.len());
        for t in &self.tensors {
            w.str(&t.name).u32(t.ggml_type.id()).u8(t.shape.len() as u8);
            for d in &t.shape {
                w.u64(*d);
            }
            w.u64(t.offset).u64(t.size).raw(&t.blake3);
        }
    }
}

impl Decode for Manifest {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let v = r.u8()?;
        if v != 1 {
            return Err(WireError::UnknownVariant {
                field: "manifest.version",
                value: u64::from(v),
            });
        }
        let name = r.str("manifest.name", MAX_NAME)?.to_owned();
        let arch = ArchParams {
            arch: r.str("manifest.arch", MAX_ARCH)?.to_owned(),
            n_layer: r.u32()?,
            n_embd: r.u32()?,
            n_head: r.u32()?,
            n_head_kv: r.u32()?,
            n_ff: r.u32()?,
            n_vocab: r.u32()?,
            n_ctx_train: r.u32()?,
        };
        let source = ModelSource {
            url: r.str("manifest.source_url", MAX_URL)?.to_owned(),
            revision: r.str("manifest.source_revision", MAX_REVISION)?.to_owned(),
        };
        let file_size = r.u64()?;
        let gguf_version = r.u32()?;
        let alignment = r.u32()?;
        let header_size = r.u64()?;
        let header_blake3 = r.array()?;
        let n = r.count(
            "manifest.tensors",
            MAX_TENSORS,
            4 + 1 + 4 + 1 + 8 + 8 + 8 + 32,
        )?;
        let mut tensors = Vec::with_capacity(n);
        for _ in 0..n {
            let name = r.str("tensor.name", gguf::MAX_TENSOR_NAME)?.to_owned();
            let ty = r.u32()?;
            let ggml_type = GgmlType::from_u32(ty).ok_or(WireError::UnknownVariant {
                field: "tensor.ggml_type",
                value: u64::from(ty),
            })?;
            let nd = r.u8()?;
            if nd == 0 || usize::from(nd) > gguf::MAX_DIMS {
                return Err(WireError::Invalid {
                    field: "tensor.n_dims",
                    reason: "must be 1..=4",
                });
            }
            let mut shape = Vec::with_capacity(usize::from(nd));
            for _ in 0..nd {
                shape.push(r.u64()?);
            }
            tensors.push(TensorEntry {
                name,
                ggml_type,
                shape,
                offset: r.u64()?,
                size: r.u64()?,
                blake3: r.array()?,
            });
        }
        let m = Manifest {
            name,
            arch,
            source,
            file_size,
            gguf_version,
            alignment,
            header_size,
            header_blake3,
            tensors,
        };
        m.validate().map_err(|reason| WireError::Invalid {
            field: "manifest",
            reason,
        })?;
        Ok(m)
    }
}

/// A manifest with its publisher's signature. Encoding: manifest,
/// `[32]` publisher key, `[64]` signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedManifest {
    manifest: Manifest,
    publisher: PublicKey,
    signature: [u8; SIGNATURE_LEN],
}

impl SignedManifest {
    /// Verify against a keyring. Returns the id and the manifest.
    pub fn verify(
        &self,
        keyring: &PublisherKeyring,
    ) -> Result<(ManifestId, &Manifest), ModelError> {
        if !keyring.is_trusted(&self.publisher) {
            return Err(ModelError::UntrustedPublisher(self.publisher.to_base64()));
        }
        let body = self.manifest.to_bytes();
        if !self
            .publisher
            .verify(MANIFEST_CONTEXT, &body, &self.signature)
        {
            return Err(ModelError::BadSignature);
        }
        Ok((self.manifest.id(), &self.manifest))
    }

    /// The manifest, *unverified*.
    pub fn manifest_unverified(&self) -> &Manifest {
        &self.manifest
    }

    /// The claimed publisher.
    pub fn publisher(&self) -> &PublicKey {
        &self.publisher
    }

    /// Strict decode with the size limit applied.
    pub fn decode_bytes(b: &[u8]) -> Result<Self, ModelError> {
        if b.len() > MAX_MANIFEST_BYTES {
            return Err(ModelError::Manifest("manifest too large".into()));
        }
        Ok(Self::from_bytes(b)?)
    }
}

impl Encode for SignedManifest {
    fn encode(&self, w: &mut Writer) {
        self.manifest.encode(w);
        w.raw(self.publisher.as_bytes()).raw(&self.signature);
    }
}

impl Decode for SignedManifest {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let manifest = Manifest::decode(r)?;
        let publisher = PublicKey::from_bytes(&r.array()?).map_err(|_| WireError::Invalid {
            field: "manifest.publisher",
            reason: "invalid Ed25519 public key",
        })?;
        Ok(Self {
            manifest,
            publisher,
            signature: r.array()?,
        })
    }
}

fn meta_u32(g: &gguf::Gguf, key: &str) -> Result<u32, ModelError> {
    let v = g
        .get(key)
        .ok_or_else(|| ModelError::Metadata(format!("missing {key}")))?;
    v.as_u64()
        .and_then(|x| u32::try_from(x).ok())
        .ok_or_else(|| ModelError::Metadata(format!("{key} must be a scalar integer")))
}

/// Extract hyperparameters from GGUF metadata.
pub fn arch_params(g: &gguf::Gguf) -> Result<ArchParams, ModelError> {
    let arch = g
        .get("general.architecture")
        .and_then(Value::as_str)
        .ok_or_else(|| ModelError::Metadata("missing general.architecture".into()))?
        .to_owned();
    let k = |s: &str| format!("{arch}.{s}");
    let n_head = meta_u32(g, &k("attention.head_count"))?;
    let n_head_kv = match g.get(&k("attention.head_count_kv")) {
        Some(_) => meta_u32(g, &k("attention.head_count_kv"))?,
        None => n_head,
    };
    let n_vocab = match g.get(&k("vocab_size")) {
        Some(_) => meta_u32(g, &k("vocab_size"))?,
        None => g
            .get("tokenizer.ggml.tokens")
            .and_then(Value::array_len)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| ModelError::Metadata("missing vocabulary size".into()))?,
    };
    Ok(ArchParams {
        n_layer: meta_u32(g, &k("block_count"))?,
        n_embd: meta_u32(g, &k("embedding_length"))?,
        n_head,
        n_head_kv,
        n_ff: meta_u32(g, &k("feed_forward_length"))?,
        n_vocab,
        n_ctx_train: meta_u32(g, &k("context_length"))?,
        arch,
    })
}

/// Hash `len` bytes of `r` with BLAKE3.
pub(crate) fn hash_reader<R: Read>(r: R, len: u64) -> std::io::Result<([u8; 32], u64)> {
    let mut h = blake3::Hasher::new();
    let mut r = r.take(len);
    let mut buf = vec![0u8; 1 << 20];
    let mut n_total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        n_total += n as u64;
    }
    Ok((*h.finalize().as_bytes(), n_total))
}

/// Build an (unsigned) manifest from a local GGUF file, hashing the header
/// blob and every tensor.
pub fn build_manifest(
    path: &Path,
    name: &str,
    source: ModelSource,
) -> Result<Manifest, ModelError> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let file_size = f.metadata()?.len();
    let (g, header) = gguf::read_header(&mut f)?;
    let arch = arch_params(&g)?;
    let header_blake3 = *blake3::hash(&header).as_bytes();
    let mut infos: Vec<_> = g.tensors.iter().collect();
    infos.sort_by_key(|t| t.offset);
    let mut tensors = Vec::with_capacity(infos.len());
    for t in infos {
        let offset = g.data_offset + t.offset;
        f.seek(SeekFrom::Start(offset))?;
        let (hash, n) = hash_reader(&mut f, t.size)?;
        if n != t.size {
            return Err(ModelError::Manifest(format!("tensor {} truncated", t.name)));
        }
        tensors.push(TensorEntry {
            name: t.name.clone(),
            ggml_type: t.ggml_type,
            shape: t.dims.clone(),
            offset,
            size: t.size,
            blake3: hash,
        });
    }
    let m = Manifest {
        name: name.to_owned(),
        arch,
        source,
        file_size,
        gguf_version: g.version,
        alignment: g.alignment,
        header_size: g.data_offset,
        header_blake3,
        tensors,
    };
    m.validate().map_err(|e| ModelError::Manifest(e.into()))?;
    tracing::info!(name, id = %m.id(), tensors = m.tensors.len(), "built manifest");
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_index_parsing() {
        assert_eq!(block_index("blk.0.attn_q.weight"), Some(0));
        assert_eq!(block_index("blk.12.ffn_up.weight"), Some(12));
        for bad in [
            "blk.x.a",
            "blk..a",
            "blk.1",
            "blk.01.a",
            "blkk.1.a",
            "output.weight",
            "blk.1.",
        ] {
            assert_eq!(block_index(bad), None, "{bad}");
        }
    }
}
