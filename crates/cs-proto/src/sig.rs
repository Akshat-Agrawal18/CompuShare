//! Domain-separated Ed25519 signatures.
//!
//! Every CompuShare signature is made over
//! `context || 0x00 || body`, where `context` is an ASCII label such as
//! `compushare/announce/v1` and `body` is a canonical [`crate::wire`]
//! encoding. Different contexts can therefore never be confused: a signature
//! on a membership certificate is not a valid signature on an announce
//! record even if the bytes happened to collide.
//!
//! Verification uses `verify_strict`, which rejects non-canonical signatures
//! and small-order public keys.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use thiserror::Error;

/// Context for provider announce records.
pub const ANNOUNCE_CONTEXT: &str = "compushare/announce/v1";
/// Context for swarm membership certificates.
pub const MEMBERSHIP_CONTEXT: &str = "compushare/membership/v1";
/// Context for swarm revocation lists.
pub const REVOCATION_CONTEXT: &str = "compushare/revocation/v1";
/// Context for model manifests.
pub const MANIFEST_CONTEXT: &str = "compushare/manifest/v1";

/// Length of an Ed25519 public key.
pub const PUBLIC_KEY_LEN: usize = 32;
/// Length of an Ed25519 signature.
pub const SIGNATURE_LEN: usize = 64;

/// Signature verification failure. Deliberately carries no detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SigError {
    /// The public key bytes are not a valid Ed25519 point.
    #[error("invalid public key")]
    InvalidPublicKey,
    /// The signature does not verify.
    #[error("bad signature")]
    BadSignature,
}

fn signing_input(context: &str, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(context.len() + 1 + body.len());
    m.extend_from_slice(context.as_bytes());
    m.push(0);
    m.extend_from_slice(body);
    m
}

/// Sign `body` under `context`.
pub fn sign(key: &SigningKey, context: &str, body: &[u8]) -> [u8; SIGNATURE_LEN] {
    key.sign(&signing_input(context, body)).to_bytes()
}

/// Verify a signature made by [`sign`].
pub fn verify(
    public_key: &[u8; PUBLIC_KEY_LEN],
    context: &str,
    body: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> Result<(), SigError> {
    let vk = VerifyingKey::from_bytes(public_key).map_err(|_| SigError::InvalidPublicKey)?;
    if vk.is_weak() {
        return Err(SigError::InvalidPublicKey);
    }
    let sig = Signature::from_bytes(signature);
    vk.verify_strict(&signing_input(context, body), &sig)
        .map_err(|_| SigError::BadSignature)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    #[test]
    fn sign_then_verify() {
        let k = key();
        let pk = k.verifying_key().to_bytes();
        let s = sign(&k, ANNOUNCE_CONTEXT, b"body");
        assert_eq!(verify(&pk, ANNOUNCE_CONTEXT, b"body", &s), Ok(()));
    }

    #[test]
    fn other_context_rejected() {
        let k = key();
        let pk = k.verifying_key().to_bytes();
        let s = sign(&k, ANNOUNCE_CONTEXT, b"body");
        assert_eq!(
            verify(&pk, MEMBERSHIP_CONTEXT, b"body", &s),
            Err(SigError::BadSignature)
        );
    }

    #[test]
    fn tampered_body_rejected() {
        let k = key();
        let pk = k.verifying_key().to_bytes();
        let s = sign(&k, ANNOUNCE_CONTEXT, b"body");
        assert_eq!(
            verify(&pk, ANNOUNCE_CONTEXT, b"bodz", &s),
            Err(SigError::BadSignature)
        );
    }

    #[test]
    fn small_order_key_rejected() {
        // The identity point encodes as 0x01 followed by zeros.
        let mut pk = [0u8; 32];
        pk[0] = 1;
        assert_eq!(
            verify(&pk, ANNOUNCE_CONTEXT, b"x", &[0u8; 64]),
            Err(SigError::InvalidPublicKey)
        );
    }
}
