//! Ed25519 key pairs and their on-disk format.
//!
//! A key file is one line of ASCII:
//!
//! ```text
//! compushare-key v1 <kind> <base64url-nopad 32-byte secret seed>\n
//! ```
//!
//! where `<kind>` is `node`, `authority` or `publisher`. The kind is checked
//! on load so that, for example, a swarm authority key cannot be started as a
//! node key by mistake. Files are created with mode `0600`, written
//! atomically, never overwritten, and refused on load if group or others can
//! access them.

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{SigningKey, VerifyingKey};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use cs_proto::PeerKey;
use cs_proto::sig::{self, SIGNATURE_LEN};

use crate::{IdentityError, fsutil};

const KEY_FILE_PREFIX: &str = "compushare-key v1";
const MAX_KEY_FILE: usize = 256;

/// What a key is for. Stored in the key file and checked on load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyKind {
    /// A node's libp2p identity.
    Node,
    /// A private swarm's certificate authority.
    Authority,
    /// A model manifest publisher.
    Publisher,
}

impl KeyKind {
    fn as_str(self) -> &'static str {
        match self {
            KeyKind::Node => "node",
            KeyKind::Authority => "authority",
            KeyKind::Publisher => "publisher",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "node" => KeyKind::Node,
            "authority" => KeyKind::Authority,
            "publisher" => KeyKind::Publisher,
            _ => return None,
        })
    }
}

/// A validated Ed25519 public key (not a small-order point).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    /// Validate raw bytes.
    pub fn from_bytes(b: &[u8; 32]) -> Result<Self, IdentityError> {
        let vk = VerifyingKey::from_bytes(b).map_err(|_| IdentityError::InvalidKey)?;
        if vk.is_weak() {
            return Err(IdentityError::InvalidKey);
        }
        Ok(Self(*b))
    }

    /// Raw 32 bytes (the form libp2p's `ed25519::PublicKey::try_from_bytes`
    /// accepts).
    pub fn to_bytes(&self) -> [u8; 32] {
        self.0
    }

    /// Borrow the raw bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Wire form used in `cs-proto` messages.
    pub fn to_peer_key(&self) -> PeerKey {
        PeerKey(self.0)
    }

    /// Verify a domain-separated signature (see [`cs_proto::sig`]).
    pub fn verify(&self, context: &str, body: &[u8], signature: &[u8; SIGNATURE_LEN]) -> bool {
        sig::verify(&self.0, context, body, signature).is_ok()
    }

    /// Base64url (no padding) text form.
    pub fn to_base64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    /// Parse the base64url text form.
    pub fn from_base64(s: &str) -> Result<Self, IdentityError> {
        let v = URL_SAFE_NO_PAD
            .decode(s.trim())
            .map_err(|_| IdentityError::Format("public key is not base64url"))?;
        let b: [u8; 32] = v
            .try_into()
            .map_err(|_| IdentityError::Format("public key must be 32 bytes"))?;
        Self::from_bytes(&b)
    }
}

impl TryFrom<PeerKey> for PublicKey {
    type Error = IdentityError;
    fn try_from(p: PeerKey) -> Result<Self, IdentityError> {
        Self::from_bytes(&p.0)
    }
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PublicKey({})", self.to_base64())
    }
}

impl std::fmt::Display for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_base64())
    }
}

/// An Ed25519 key pair. The secret is zeroized on drop and never printed.
pub struct Keypair {
    signing: SigningKey,
}

impl std::fmt::Debug for Keypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keypair")
            .field("public", &self.public_key())
            .finish_non_exhaustive()
    }
}

impl PartialEq for Keypair {
    fn eq(&self, other: &Self) -> bool {
        self.signing
            .as_bytes()
            .ct_eq(other.signing.as_bytes())
            .into()
    }
}

impl Eq for Keypair {}

impl Keypair {
    /// Generate a fresh key from the OS random source.
    pub fn generate() -> Result<Self, IdentityError> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut seed[..]).map_err(|_| IdentityError::Random)?;
        Ok(Self::from_seed(&seed))
    }

    /// Build from a 32-byte secret seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            signing: SigningKey::from_bytes(seed),
        }
    }

    /// Copy of the secret seed, zeroized on drop. Needed to build the libp2p
    /// identity (`ed25519::SecretKey::try_from_bytes`).
    pub fn secret_seed(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.signing.to_bytes())
    }

    /// Public half.
    pub fn public_key(&self) -> PublicKey {
        PublicKey(self.signing.verifying_key().to_bytes())
    }

    /// The underlying `ed25519-dalek` key, for `cs-proto` signing helpers.
    pub fn signing_key(&self) -> &SigningKey {
        &self.signing
    }

    /// Sign `body` under a domain-separation `context`.
    pub fn sign(&self, context: &str, body: &[u8]) -> [u8; SIGNATURE_LEN] {
        sig::sign(&self.signing, context, body)
    }

    fn encode_file(&self, kind: KeyKind) -> Zeroizing<String> {
        let seed = self.secret_seed();
        let mut b64 = Zeroizing::new(String::with_capacity(44));
        URL_SAFE_NO_PAD.encode_string(&seed[..], &mut b64);
        let mut s = Zeroizing::new(String::with_capacity(96));
        s.push_str(KEY_FILE_PREFIX);
        s.push(' ');
        s.push_str(kind.as_str());
        s.push(' ');
        s.push_str(&b64);
        s.push('\n');
        s
    }

    fn decode_file(bytes: &[u8], kind: KeyKind) -> Result<Self, IdentityError> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| IdentityError::Format("key file is not UTF-8"))?;
        let line = text.strip_suffix('\n').unwrap_or(text);
        let rest = line
            .strip_prefix(KEY_FILE_PREFIX)
            .and_then(|r| r.strip_prefix(' '))
            .ok_or(IdentityError::Format("not a compushare v1 key file"))?;
        let (k, b64) = rest
            .split_once(' ')
            .ok_or(IdentityError::Format("malformed key file"))?;
        let found = KeyKind::parse(k).ok_or(IdentityError::Format("unknown key kind"))?;
        if found != kind {
            return Err(IdentityError::KindMismatch {
                expected: kind,
                found,
            });
        }
        let raw = Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(b64)
                .map_err(|_| IdentityError::Format("key is not base64url"))?,
        );
        if raw.len() != 32 {
            return Err(IdentityError::Format("key must be 32 bytes"));
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        seed.copy_from_slice(&raw);
        Ok(Self::from_seed(&seed))
    }

    /// Save to a new file. Fails with [`IdentityError::AlreadyExists`] rather
    /// than replacing an existing key.
    pub fn save_new(&self, path: &Path, kind: KeyKind) -> Result<(), IdentityError> {
        fsutil::write_new_private(path, self.encode_file(kind).as_bytes())?;
        tracing::info!(path = %path.display(), kind = kind.as_str(), public = %self.public_key(), "saved new key");
        Ok(())
    }

    /// Load a key file of the given kind.
    pub fn load(path: &Path, kind: KeyKind) -> Result<Self, IdentityError> {
        let bytes = fsutil::read_private(path, MAX_KEY_FILE)?;
        Self::decode_file(&bytes, kind)
    }

    /// Load the key at `path`, or generate and save one if the file does not
    /// exist. Returns the key and whether it was created.
    pub fn load_or_generate(path: &Path, kind: KeyKind) -> Result<(Self, bool), IdentityError> {
        match Self::load(path, kind) {
            Ok(k) => Ok((k, false)),
            Err(IdentityError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                let k = Self::generate()?;
                match k.save_new(path, kind) {
                    Ok(()) => Ok((k, true)),
                    // Lost a race with another process: use its key.
                    Err(IdentityError::AlreadyExists(_)) => Ok((Self::load(path, kind)?, false)),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_round_trip() {
        let k = Keypair::from_seed(&[5; 32]);
        let f = k.encode_file(KeyKind::Node);
        assert!(f.starts_with("compushare-key v1 node "));
        assert_eq!(
            Keypair::decode_file(f.as_bytes(), KeyKind::Node).unwrap(),
            k
        );
    }

    #[test]
    fn kind_mismatch_rejected() {
        let k = Keypair::from_seed(&[5; 32]);
        let f = k.encode_file(KeyKind::Authority);
        assert!(matches!(
            Keypair::decode_file(f.as_bytes(), KeyKind::Node),
            Err(IdentityError::KindMismatch { .. })
        ));
    }

    #[test]
    fn garbage_rejected() {
        for g in [
            &b""[..],
            b"compushare-key v1 node",
            b"compushare-key v1 node AAAA\n",
            b"\xff",
        ] {
            assert!(Keypair::decode_file(g, KeyKind::Node).is_err());
        }
    }

    #[test]
    fn debug_does_not_leak_secret() {
        let k = Keypair::from_seed(&[0xab; 32]);
        let d = format!("{k:?}");
        assert!(!d.contains("171"), "{d}");
        assert!(!d.to_lowercase().contains("abab"));
    }

    #[test]
    fn public_key_base64_round_trip() {
        let p = Keypair::from_seed(&[1; 32]).public_key();
        assert_eq!(PublicKey::from_base64(&p.to_base64()).unwrap(), p);
    }
}
