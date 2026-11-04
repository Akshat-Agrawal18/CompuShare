//! Content-addressed local model store.
//!
//! Layout under the data directory:
//!
//! ```text
//! blobs/<h0h1>/<blake3 hex>     verified header blobs and tensors
//! tmp/                          partial downloads and in-progress writes
//! manifests/<manifest id>.csm   signed manifests (binary encoding)
//! slices/<manifest id>-<sel>.gguf   assembled slice GGUFs
//! ```
//!
//! Every blob is written to `tmp/`, hashed, compared with the expected
//! BLAKE3, fsynced and renamed into place, so `blobs/` only ever holds
//! verified content.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use cs_proto::{Encode, ManifestId};

use crate::ModelError;
use crate::gguf::{self, GgmlType};
use crate::manifest::{Manifest, SignedManifest, TensorSelection, hash_reader};

fn hex(h: &[u8; 32]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_tag() -> Result<String, ModelError> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|_| ModelError::Io(std::io::Error::other("OS RNG failed")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn sync_dir(p: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(p) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = p;
}

/// A content-addressed store rooted at a data directory.
#[derive(Debug, Clone)]
pub struct ModelStore {
    root: PathBuf,
}

impl ModelStore {
    /// Open (creating directories as needed).
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, ModelError> {
        let root = root.into();
        for d in ["blobs", "tmp", "manifests", "slices"] {
            fs::create_dir_all(root.join(d))?;
        }
        Ok(Self { root })
    }

    /// Root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path where a verified blob lives.
    pub fn blob_path(&self, hash: &[u8; 32]) -> PathBuf {
        let h = hex(hash);
        self.root.join("blobs").join(&h[..2]).join(h)
    }

    /// Path of the partial download for a blob.
    pub fn partial_path(&self, hash: &[u8; 32]) -> PathBuf {
        self.root.join("tmp").join(format!("{}.partial", hex(hash)))
    }

    /// Whether a blob of the right size is present.
    pub fn has_blob(&self, hash: &[u8; 32], size: u64) -> bool {
        fs::metadata(self.blob_path(hash)).is_ok_and(|m| m.is_file() && m.len() == size)
    }

    /// Re-hash a stored blob.
    pub fn verify_blob(&self, hash: &[u8; 32], size: u64) -> Result<(), ModelError> {
        let f = File::open(self.blob_path(hash))?;
        let (h, n) = hash_reader(f, size + 1)?;
        if n != size || &h != hash {
            return Err(ModelError::HashMismatch(hex(hash)));
        }
        Ok(())
    }

    /// Store bytes whose hash must equal `hash`.
    pub fn put_blob(&self, hash: &[u8; 32], data: &[u8]) -> Result<(), ModelError> {
        if blake3::hash(data).as_bytes() != hash {
            return Err(ModelError::HashMismatch(hex(hash)));
        }
        let tmp = self
            .root
            .join("tmp")
            .join(format!("{}.{}", hex(hash), random_tag()?));
        let r = (|| {
            let mut f = File::create(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
            self.install(&tmp, hash)
        })();
        let _ = fs::remove_file(&tmp);
        r
    }

    fn install(&self, tmp: &Path, hash: &[u8; 32]) -> Result<(), ModelError> {
        let dst = self.blob_path(hash);
        let dir = dst
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.root.join("blobs"));
        fs::create_dir_all(&dir)?;
        fs::rename(tmp, &dst)?;
        sync_dir(&dir);
        Ok(())
    }

    /// Verify a completed partial download and move it into `blobs/`. On a
    /// mismatch the partial file is deleted.
    pub fn commit_partial(&self, hash: &[u8; 32], size: u64) -> Result<(), ModelError> {
        let p = self.partial_path(hash);
        let f = OpenOptions::new().read(true).write(true).open(&p)?;
        let (h, n) = hash_reader(&f, size + 1)?;
        if n != size || &h != hash {
            drop(f);
            let _ = fs::remove_file(&p);
            return Err(ModelError::HashMismatch(hex(hash)));
        }
        f.sync_all()?;
        drop(f);
        self.install(&p, hash)
    }

    /// Save a signed manifest under its id. Idempotent.
    pub fn save_manifest(&self, m: &SignedManifest) -> Result<PathBuf, ModelError> {
        let id = m.manifest_unverified().id();
        let dst = self.manifest_path(&id);
        if dst.exists() {
            return Ok(dst);
        }
        let tmp = self
            .root
            .join("tmp")
            .join(format!("{id}.csm.{}", random_tag()?));
        let r = (|| {
            let mut f = File::create(&tmp)?;
            f.write_all(&m.to_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, &dst)?;
            sync_dir(&self.root.join("manifests"));
            Ok(dst.clone())
        })();
        let _ = fs::remove_file(&tmp);
        r
    }

    fn manifest_path(&self, id: &ManifestId) -> PathBuf {
        self.root.join("manifests").join(format!("{id}.csm"))
    }

    /// Load a stored manifest. The caller must still verify its signature.
    pub fn load_manifest(&self, id: &ManifestId) -> Result<SignedManifest, ModelError> {
        let mut b = Vec::new();
        File::open(self.manifest_path(id))?
            .take(crate::manifest::MAX_MANIFEST_BYTES as u64 + 1)
            .read_to_end(&mut b)?;
        let m = SignedManifest::decode_bytes(&b)?;
        if m.manifest_unverified().id() != *id {
            return Err(ModelError::Manifest(
                "stored manifest does not match its id".into(),
            ));
        }
        Ok(m)
    }

    /// Path of the slice GGUF for a selection.
    pub fn slice_path(&self, id: &ManifestId, sel: &TensorSelection) -> PathBuf {
        self.root
            .join("slices")
            .join(format!("{id}-{}.gguf", sel.label()))
    }

    /// Whether every blob needed for `sel` is present.
    pub fn has_selection(&self, m: &Manifest, sel: &TensorSelection) -> Result<bool, ModelError> {
        Ok(self.has_blob(&m.header_blake3, m.header_size)
            && m.select(sel)?
                .iter()
                .all(|t| self.has_blob(&t.blake3, t.size)))
    }

    /// Assemble the slice GGUF for `sel` from stored blobs: the original
    /// metadata unchanged, only the selected tensors, offsets recomputed and
    /// aligned. Every blob is re-hashed while copying. Returns its path.
    pub fn build_slice(&self, m: &Manifest, sel: &TensorSelection) -> Result<PathBuf, ModelError> {
        let id = m.id();
        let dst = self.slice_path(&id, sel);
        if dst.exists() {
            return Ok(dst);
        }
        let selected = m.select(sel)?;

        let mut header = Vec::new();
        File::open(self.blob_path(&m.header_blake3))?
            .take(m.header_size + 1)
            .read_to_end(&mut header)?;
        if header.len() as u64 != m.header_size
            || blake3::hash(&header).as_bytes() != &m.header_blake3
        {
            return Err(ModelError::HashMismatch(hex(&m.header_blake3)));
        }
        let g = gguf::parse(&header, None)?;
        check_header_matches(&g, m)?;

        let infos: Vec<(&str, GgmlType, &[u64], u64)> = selected
            .iter()
            .map(|t| (t.name.as_str(), t.ggml_type, t.shape.as_slice(), t.size))
            .collect();
        let (out_header, _) = gguf::layout_header(
            g.version,
            g.alignment,
            g.kv.len() as u64,
            &header[g.kv_range.clone()],
            &infos,
        )?;

        let tmp = self
            .root
            .join("tmp")
            .join(format!("slice-{}.{}", id, random_tag()?));
        let r = (|| {
            let f = File::create(&tmp)?;
            let mut w = BufWriter::with_capacity(1 << 20, f);
            w.write_all(&out_header)?;
            let mut buf = vec![0u8; 1 << 20];
            for t in &selected {
                let mut src = File::open(self.blob_path(&t.blake3))?;
                let mut h = blake3::Hasher::new();
                let mut left = t.size;
                while left > 0 {
                    let cap = left.min(buf.len() as u64) as usize;
                    let n = src.read(&mut buf[..cap])?;
                    if n == 0 {
                        return Err(ModelError::HashMismatch(hex(&t.blake3)));
                    }
                    h.update(&buf[..n]);
                    w.write_all(&buf[..n])?;
                    left -= n as u64;
                }
                if h.finalize().as_bytes() != &t.blake3 || src.read(&mut [0u8; 1])? != 0 {
                    return Err(ModelError::HashMismatch(hex(&t.blake3)));
                }
                let pad = gguf::padding(t.size, g.alignment) as usize;
                w.write_all(&vec![0u8; pad])?;
            }
            let f = w.into_inner().map_err(|e| e.into_error())?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &dst)?;
            sync_dir(&self.root.join("slices"));
            Ok(dst.clone())
        })();
        let _ = fs::remove_file(&tmp);
        if r.is_ok() {
            tracing::info!(path = %dst.display(), tensors = selected.len(), "built slice GGUF");
        }
        r
    }

    /// Read `len` bytes at `offset` of a stored blob (for serving chunks to
    /// peers). Fails if the range is outside the blob.
    pub fn read_blob_range(
        &self,
        hash: &[u8; 32],
        size: u64,
        offset: u64,
        len: u32,
    ) -> Result<Vec<u8>, ModelError> {
        let end = offset
            .checked_add(u64::from(len))
            .ok_or(ModelError::Range)?;
        if end > size {
            return Err(ModelError::Range);
        }
        let mut f = File::open(self.blob_path(hash))?;
        f.seek(SeekFrom::Start(offset))?;
        let mut out = vec![0u8; len as usize];
        f.read_exact(&mut out)?;
        Ok(out)
    }
}

fn check_header_matches(g: &gguf::Gguf, m: &Manifest) -> Result<(), ModelError> {
    if g.data_offset != m.header_size
        || g.alignment != m.alignment
        || g.tensors.len() != m.tensors.len()
    {
        return Err(ModelError::Manifest(
            "header blob does not match manifest".into(),
        ));
    }
    for t in &g.tensors {
        let e = m
            .tensor(&t.name)
            .ok_or_else(|| ModelError::Manifest(format!("tensor {} not in manifest", t.name)))?;
        if e.ggml_type != t.ggml_type
            || e.shape != t.dims
            || e.offset != g.data_offset + t.offset
            || e.size != t.size
        {
            return Err(ModelError::Manifest(format!(
                "tensor {} differs from manifest",
                t.name
            )));
        }
    }
    Ok(())
}
