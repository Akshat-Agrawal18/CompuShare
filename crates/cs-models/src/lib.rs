//! CompuShare v2 model handling.
//!
//! - [`gguf`]: strict GGUF reader and a minimal writer.
//! - [`manifest`]: signed manifests pinning every tensor by BLAKE3, built
//!   from a local GGUF with [`build_manifest`].
//! - [`keyring`]: trusted publisher keys.
//! - [`store`]: content-addressed store and slice-GGUF assembly.
//! - [`download`]: resumable, verified downloads from HTTP and other
//!   [`ChunkSource`]s.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod download;
pub mod gguf;
pub mod keyring;
pub mod manifest;
pub mod store;

pub use download::{
    ChunkFetch, ChunkSource, DownloadConfig, Downloader, FetchReport, HttpSource, SourceError,
};
pub use keyring::PublisherKeyring;
pub use manifest::{
    ArchParams, Manifest, ModelSource, SignedManifest, TensorEntry, TensorSelection, build_manifest,
};
pub use store::ModelStore;

/// Errors from model handling.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// Filesystem failure.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    /// The GGUF file is malformed or unsupported.
    #[error(transparent)]
    Gguf(#[from] gguf::GgufError),
    /// Required GGUF metadata is missing or has the wrong type.
    #[error("GGUF metadata: {0}")]
    Metadata(String),
    /// A manifest is malformed or inconsistent.
    #[error("manifest: {0}")]
    Manifest(String),
    /// The manifest decoding failed.
    #[error("manifest decode: {0}")]
    Wire(#[from] cs_proto::WireError),
    /// The manifest's publisher is not in the keyring.
    #[error("untrusted manifest publisher {0}")]
    UntrustedPublisher(String),
    /// The manifest signature does not verify.
    #[error("bad manifest signature")]
    BadSignature,
    /// A tensor selection is invalid for the model.
    #[error("selection: {0}")]
    Selection(String),
    /// Content did not match its BLAKE3 hash.
    #[error("BLAKE3 mismatch for blob {0}")]
    HashMismatch(String),
    /// A requested range lies outside a blob.
    #[error("range outside blob")]
    Range,
    /// Downloading failed.
    #[error("download: {0}")]
    Download(String),
    /// Keyring file is malformed.
    #[error("keyring: {0}")]
    Keyring(String),
}
