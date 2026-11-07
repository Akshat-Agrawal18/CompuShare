//! CompuShare v2 identity and private-swarm membership.
//!
//! - [`Keypair`] / [`PublicKey`]: Ed25519 keys for nodes, swarm authorities
//!   and manifest publishers, persisted as owner-only files (`0600` on Unix,
//!   a protected user + `SYSTEM` DACL on Windows) that are written
//!   atomically and never overwritten.
//! - [`SwarmAuthority`], [`TrustAnchor`], [`SignedCert`]: membership
//!   certificates signed by the swarm authority under the
//!   `compushare/membership/v1` context, with clock-skew-tolerant
//!   verification.
//! - [`RevocationList`]: signed, versioned revocation of serials and keys.
//! - [`InviteToken`]: `csinv1.` tokens carrying the trust anchor, the
//!   member's certificate, an optional pnet key and bootstrap addresses.
//! - [`PreSharedKey`]: libp2p pnet keys in the `/key/swarm/psk/1.0.0/` format.
//!
//! Secrets are zeroized on drop, compared in constant time and never shown
//! by `Debug`.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::path::PathBuf;

mod fsutil;
pub mod invite;
pub mod keys;
pub mod psk;
pub mod swarm;
#[cfg(windows)]
mod winacl;

pub use fsutil::create_new_private;
pub use invite::InviteToken;
pub use keys::{KeyKind, Keypair, PublicKey};
pub use psk::PreSharedKey;
pub use swarm::{
    CertError, Member, MembershipCert, RevocationList, Role, SignedCert, SignedRevocationList,
    SwarmAuthority, TrustAnchor, swarm_id_for,
};

/// Errors from key handling, files and token parsing.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// Filesystem failure.
    #[error("{}: {source}", path.display())]
    Io {
        /// File involved.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// Refused to overwrite an existing file.
    #[error("{} already exists; refusing to overwrite", .0.display())]
    AlreadyExists(PathBuf),
    /// A secret file is accessible to group or others.
    #[error("{} has mode {mode:o}; secret files must not be accessible by group or others (chmod 600)", path.display())]
    InsecurePermissions {
        /// File involved.
        path: PathBuf,
        /// Its permission bits.
        mode: u32,
    },
    /// A secret file's Windows ACL lets someone other than the current
    /// user, `SYSTEM` or `Administrators` read or change it.
    #[error(
        "{} is accessible to {trustee}; secret files must be accessible only by you, SYSTEM and Administrators (fix: icacls \"{}\" /inheritance:r /grant:r \"%USERNAME%:F\" /grant:r SYSTEM:F)",
        path.display(),
        path.display()
    )]
    InsecureAcl {
        /// File involved.
        path: PathBuf,
        /// Account or group that has access, as a name and/or SID string.
        trustee: String,
    },
    /// Malformed file or token.
    #[error("format: {0}")]
    Format(&'static str),
    /// A key file holds a different kind of key.
    #[error("expected a {expected:?} key, found a {found:?} key")]
    KindMismatch {
        /// Kind requested.
        expected: KeyKind,
        /// Kind in the file.
        found: KeyKind,
    },
    /// Bytes are not a valid Ed25519 public key.
    #[error("invalid public key")]
    InvalidKey,
    /// The OS random source failed.
    #[error("OS random number generator failed")]
    Random,
    /// Certificate validation failed.
    #[error(transparent)]
    Cert(#[from] CertError),
    /// Binary decoding failed.
    #[error("decode: {0}")]
    Wire(#[from] cs_proto::WireError),
}
