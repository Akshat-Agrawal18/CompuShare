//! Provider records: DHT keys, verification and a local book of verified
//! records.
//!
//! Kademlia stores *provider announcements* (peer ids) under keys derived
//! from the swarm id, the manifest id and, for exact-range lookups, the
//! layer range. The signed [`ProviderRecord`] itself is fetched from the
//! provider over `/compushare/2/announce` (or pushed by it) and accepted only
//! if it is signed by the key of the peer that sent it, so records are never
//! relayed by third parties.

use std::collections::HashMap;
use std::net::IpAddr;

use cs_proto::announce::{ProviderRecord, RecordError, SignedProviderRecord};
use cs_proto::{LayerRange, ManifestId, PeerKey, SwarmId};
use libp2p::kad::RecordKey;
use libp2p::multiaddr::Protocol;
use libp2p::{Multiaddr, PeerId};

use crate::keys::key_from_peer_id;

/// Allowed clock skew when checking record validity windows.
pub const RECORD_SKEW_SECS: u64 = 120;
/// Most records kept in a book.
pub const MAX_BOOK_RECORDS: usize = 16_384;
/// Most records kept per provider key. A provider serves a few ranges of a
/// few models; this stops one peer from filling the book.
pub const MAX_RECORDS_PER_PEER: usize = 64;

/// The swarm id used by the public network.
pub fn public_swarm_id() -> SwarmId {
    SwarmId(blake3::derive_key(
        "compushare public-swarm-id v1",
        b"public",
    ))
}

/// DHT key under which providers of any range of `manifest` announce.
pub fn manifest_key(swarm: &SwarmId, manifest: &ManifestId) -> RecordKey {
    let mut h = blake3::Hasher::new_derive_key("compushare dht-manifest-key v1");
    h.update(swarm.as_bytes()).update(manifest.as_bytes());
    RecordKey::new(h.finalize().as_bytes())
}

/// DHT key for providers of exactly `layers` of `manifest`.
pub fn range_key(swarm: &SwarmId, manifest: &ManifestId, layers: &LayerRange) -> RecordKey {
    let mut h = blake3::Hasher::new_derive_key("compushare dht-range-key v1");
    h.update(swarm.as_bytes())
        .update(manifest.as_bytes())
        .update(&layers.start().to_le_bytes())
        .update(&layers.end().to_le_bytes());
    RecordKey::new(h.finalize().as_bytes())
}

/// Network prefix used to spread a route over different networks: the /24
/// for IPv4 and the /48 for IPv6. Relay circuit addresses yield the relay's
/// prefix, which is what traffic actually shares.
pub fn ip_prefix(addr: &Multiaddr) -> Option<String> {
    addr.iter().find_map(|p| match p {
        Protocol::Ip4(ip) => Some(prefix_of(IpAddr::V4(ip))),
        Protocol::Ip6(ip) => Some(prefix_of(IpAddr::V6(ip))),
        _ => None,
    })
}

fn prefix_of(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.{}.0/24", o[0], o[1], o[2])
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}::/48", s[0], s[1], s[2])
        }
    }
}

/// A verified record with what the network knows about its provider.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordInfo {
    /// The verified record.
    pub record: ProviderRecord,
    /// The provider's peer id.
    pub peer_id: PeerId,
    /// Network prefix of the provider's current connection, if connected.
    pub ip_prefix: Option<String>,
}

type BookKey = (PeerKey, ManifestId, LayerRange);

/// Verified records, newest `seq` per `(peer, manifest, layers)`.
#[derive(Debug)]
pub struct RecordBook {
    swarm: SwarmId,
    records: HashMap<BookKey, (SignedProviderRecord, PeerId)>,
}

impl RecordBook {
    /// An empty book for one swarm.
    pub fn new(swarm: SwarmId) -> Self {
        Self {
            swarm,
            records: HashMap::new(),
        }
    }

    /// Verify `rec` as received from `from` at `now` and keep it if it is
    /// new or newer. Returns whether it was stored.
    pub fn insert(
        &mut self,
        rec: SignedProviderRecord,
        from: &PeerId,
        now: u64,
    ) -> Result<bool, RecordError> {
        let r = rec.verify(&self.swarm, now, RECORD_SKEW_SECS)?.clone();
        if key_from_peer_id(from) != Some(r.peer) {
            // Signed by someone other than the sender: never accept relayed
            // records.
            return Err(RecordError::KeyMismatch);
        }
        let k = (r.peer, r.manifest_id, r.layers);
        if let Some((old, _)) = self.records.get(&k) {
            if old.record_unverified().seq >= r.seq {
                return Ok(false);
            }
        } else if let Some(victim) = self.full_peer_victim(&r.peer) {
            // This peer is at its cap: its record that expires first makes
            // room, never another peer's.
            self.records.remove(&victim);
        } else if self.records.len() >= MAX_BOOK_RECORDS {
            self.prune(now);
            if self.records.len() >= MAX_BOOK_RECORDS {
                return Ok(false);
            }
        }
        self.records.insert(k, (rec, *from));
        Ok(true)
    }

    /// When `peer` holds [`MAX_RECORDS_PER_PEER`] records, the key of the
    /// one that expires first.
    fn full_peer_victim(&self, peer: &PeerKey) -> Option<BookKey> {
        let mine: Vec<(&BookKey, u64)> = self
            .records
            .iter()
            .filter(|(k, _)| k.0 == *peer)
            .map(|(k, (r, _))| (k, r.record_unverified().expires_at))
            .collect();
        if mine.len() < MAX_RECORDS_PER_PEER {
            return None;
        }
        mine.into_iter().min_by_key(|(_, e)| *e).map(|(k, _)| *k)
    }

    /// Drop expired records.
    pub fn prune(&mut self, now: u64) {
        self.records.retain(|_, (r, _)| {
            now < r
                .record_unverified()
                .expires_at
                .saturating_add(RECORD_SKEW_SECS)
        });
    }

    /// Drop every record of a peer.
    pub fn remove_peer(&mut self, peer: &PeerId) {
        self.records.retain(|_, (_, p)| p != peer);
    }

    /// Unexpired records for a manifest (all manifests if `None`).
    pub fn records(
        &self,
        manifest: Option<&ManifestId>,
        now: u64,
    ) -> Vec<(ProviderRecord, PeerId)> {
        self.records
            .values()
            .filter(|(r, _)| {
                let r = r.record_unverified();
                manifest.is_none_or(|m| r.manifest_id == *m)
                    && now < r.expires_at.saturating_add(RECORD_SKEW_SECS)
            })
            .map(|(r, p)| (r.record_unverified().clone(), *p))
            .collect()
    }

    /// Number of records held.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether the book is empty.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs_proto::Backend;

    use crate::keys::libp2p_keypair;

    fn rec(
        k: &cs_identity::Keypair,
        swarm: SwarmId,
        seq: u64,
        issued: u64,
    ) -> SignedProviderRecord {
        let r = ProviderRecord {
            swarm_id: swarm,
            peer: k.public_key().to_peer_key(),
            manifest_id: ManifestId([5; 32]),
            layers: LayerRange::new(0, 4).unwrap(),
            backend: Backend::Cpu,
            throughput_tps: 10.0,
            free_sessions: 1,
            max_sessions: 2,
            n_ctx_max: 512,
            issued_at: issued,
            expires_at: issued + 600,
            seq,
        };
        SignedProviderRecord::sign(r, k.signing_key()).unwrap()
    }

    fn pid(k: &cs_identity::Keypair) -> PeerId {
        libp2p_keypair(k).unwrap().public().to_peer_id()
    }

    #[test]
    fn newest_seq_wins_and_expiry() {
        let k = cs_identity::Keypair::from_seed(&[4; 32]);
        let s = public_swarm_id();
        let mut b = RecordBook::new(s);
        assert!(b.insert(rec(&k, s, 2, 1000), &pid(&k), 1000).unwrap());
        assert!(!b.insert(rec(&k, s, 1, 1000), &pid(&k), 1000).unwrap());
        assert!(b.insert(rec(&k, s, 3, 1000), &pid(&k), 1000).unwrap());
        assert_eq!(b.records(None, 1000)[0].0.seq, 3);
        assert!(b.records(Some(&ManifestId([5; 32])), 1730).is_empty());
        b.prune(1800);
        assert!(b.is_empty());
    }

    #[test]
    fn relayed_or_foreign_records_rejected() {
        let k = cs_identity::Keypair::from_seed(&[4; 32]);
        let other = cs_identity::Keypair::from_seed(&[5; 32]);
        let s = public_swarm_id();
        let mut b = RecordBook::new(s);
        assert_eq!(
            b.insert(rec(&k, s, 1, 1000), &pid(&other), 1000),
            Err(RecordError::KeyMismatch)
        );
        assert_eq!(
            b.insert(rec(&k, SwarmId([1; 32]), 1, 1000), &pid(&k), 1000),
            Err(RecordError::WrongSwarm)
        );
        assert_eq!(
            b.insert(rec(&k, s, 1, 1000), &pid(&k), 5000),
            Err(RecordError::Expired)
        );
    }

    #[test]
    fn one_peer_cannot_fill_the_book() {
        let k = cs_identity::Keypair::from_seed(&[4; 32]);
        let other = cs_identity::Keypair::from_seed(&[6; 32]);
        let s = public_swarm_id();
        let mut b = RecordBook::new(s);
        let rec_for = |k: &cs_identity::Keypair, m: u8, issued: u64| {
            let r = ProviderRecord {
                manifest_id: ManifestId([m; 32]),
                ..rec(k, s, 1, issued).record_unverified().clone()
            };
            SignedProviderRecord::sign(r, k.signing_key()).unwrap()
        };
        for m in 0..200u8 {
            assert!(
                b.insert(rec_for(&k, m, 900 + u64::from(m)), &pid(&k), 1050)
                    .unwrap()
            );
        }
        assert_eq!(b.len(), MAX_RECORDS_PER_PEER);
        // The newest ones were kept.
        assert!(!b.records(Some(&ManifestId([199; 32])), 1050).is_empty());
        assert!(b.records(Some(&ManifestId([0; 32])), 1050).is_empty());
        // Another peer is unaffected.
        assert!(
            b.insert(rec_for(&other, 0, 1000), &pid(&other), 1050)
                .unwrap()
        );
        assert_eq!(b.len(), MAX_RECORDS_PER_PEER + 1);
    }

    #[test]
    fn keys_are_distinct_and_prefixes_group() {
        let s = public_swarm_id();
        let m = ManifestId([1; 32]);
        assert_ne!(
            manifest_key(&s, &m),
            range_key(&s, &m, &LayerRange::new(0, 1).unwrap())
        );
        assert_ne!(
            range_key(&s, &m, &LayerRange::new(0, 1).unwrap()),
            range_key(&s, &m, &LayerRange::new(0, 2).unwrap())
        );
        let a: Multiaddr = "/ip4/10.1.2.3/tcp/1".parse().unwrap();
        let b: Multiaddr = "/ip4/10.1.2.200/udp/1/quic-v1".parse().unwrap();
        assert_eq!(ip_prefix(&a), ip_prefix(&b));
        let c: Multiaddr = "/ip6/2001:db8:1:2::1/tcp/1".parse().unwrap();
        assert_eq!(ip_prefix(&c).unwrap(), "2001:db8:1::/48");
    }
}
