//! Conversions between CompuShare node keys and libp2p identities.
//!
//! Node keys are Ed25519. A libp2p `PeerId` for an Ed25519 key is the
//! identity multihash of the protobuf-encoded public key, so the raw key can
//! be recovered from the peer id alone; membership certificates bind exactly
//! that key.

use cs_proto::PeerKey;
use libp2p::PeerId;
use libp2p::identity;

use crate::NetError;

/// Multihash code of the identity hash.
const IDENTITY_MULTIHASH: u64 = 0;

/// The libp2p keypair for a node key (same Ed25519 secret).
pub fn libp2p_keypair(key: &cs_identity::Keypair) -> Result<identity::Keypair, NetError> {
    let mut seed = key.secret_seed();
    // `ed25519_from_bytes` zeroizes the buffer it is given; `seed` is
    // zeroized on drop as well.
    identity::Keypair::ed25519_from_bytes(&mut seed[..]).map_err(|e| NetError::Key(e.to_string()))
}

/// The libp2p peer id of a raw Ed25519 node key.
pub fn peer_id_from_key(key: &PeerKey) -> Result<PeerId, NetError> {
    let pk = identity::ed25519::PublicKey::try_from_bytes(&key.0)
        .map_err(|e| NetError::Key(e.to_string()))?;
    Ok(identity::PublicKey::from(pk).to_peer_id())
}

/// The raw Ed25519 key inside a peer id, if it is an Ed25519 identity peer
/// id. Peer ids of other key types (hashed RSA keys, secp256k1) yield `None`
/// and are never accepted as CompuShare members.
pub fn key_from_peer_id(peer: &PeerId) -> Option<PeerKey> {
    let mh: &libp2p::multihash::Multihash<64> = peer.as_ref();
    if mh.code() != IDENTITY_MULTIHASH {
        return None;
    }
    let pk = identity::PublicKey::try_decode_protobuf(mh.digest()).ok()?;
    let ed = pk.try_into_ed25519().ok()?;
    Some(PeerKey(ed.to_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keypair_and_peer_id_agree_with_node_key() {
        let k = cs_identity::Keypair::from_seed(&[7; 32]);
        let lk = libp2p_keypair(&k).unwrap();
        let pid = lk.public().to_peer_id();
        let pk = k.public_key().to_peer_key();
        assert_eq!(peer_id_from_key(&pk).unwrap(), pid);
        assert_eq!(key_from_peer_id(&pid), Some(pk));
    }

    #[test]
    fn random_peer_id_has_no_ed25519_key() {
        // PeerId::random() is an identity multihash of random bytes, which
        // does not decode as a public key.
        assert_eq!(key_from_peer_id(&PeerId::random()), None);
    }
}
