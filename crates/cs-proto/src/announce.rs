//! `/compushare/2/announce`: signed provider records.
//!
//! A provider periodically signs a [`ProviderRecord`] with its node key and
//! offers it to swarm members. Records are short-lived (at most
//! [`MAX_RECORD_TTL_SECS`]) and carry a sequence number so that a newer
//! record replaces an older one. Records only describe what a provider
//! claims; consumers combine them with their own first-hand measurements.
//! Nothing reputational is relayed.

use ed25519_dalek::SigningKey;

use crate::error::ErrorMsg;
use crate::frame::Message;
use crate::sig::{self, ANNOUNCE_CONTEXT, SIGNATURE_LEN};
use crate::types::{Backend, LayerRange, ManifestId, PeerKey, SwarmId};
use crate::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

/// Protocol name.
pub const PROTOCOL: &str = "/compushare/2/announce";
/// Longest lifetime a record may claim.
pub const MAX_RECORD_TTL_SECS: u64 = 3600;
/// Most records in one message.
pub const MAX_RECORDS: usize = 16;
/// Upper bound on claimed throughput, tokens per second.
pub const MAX_THROUGHPUT: f32 = 1.0e7;
/// Largest context a record may advertise.
pub const MAX_CTX: u32 = 1 << 20;

/// What a provider serves, as claimed by the provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRecord {
    /// Swarm the record is valid in (prevents cross-swarm replay).
    pub swarm_id: SwarmId,
    /// The provider's node public key.
    pub peer: PeerKey,
    /// Model manifest served.
    pub manifest_id: ManifestId,
    /// Blocks served.
    pub layers: LayerRange,
    /// Compute backend.
    pub backend: Backend,
    /// Self-measured decode throughput, tokens per second for one session.
    pub throughput_tps: f32,
    /// Sessions that can be opened right now.
    pub free_sessions: u32,
    /// Total session slots.
    pub max_sessions: u32,
    /// Largest `n_ctx` a session may request.
    pub n_ctx_max: u32,
    /// Unix seconds when the record was signed.
    pub issued_at: u64,
    /// Unix seconds after which the record must be ignored.
    pub expires_at: u64,
    /// Monotonic sequence number; higher replaces lower for the same
    /// `(peer, manifest_id, layers)`.
    pub seq: u64,
}

/// Why a record was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// A field is out of range.
    #[error("invalid record: {0}")]
    Invalid(&'static str),
    /// The signing key does not match `peer`.
    #[error("signing key does not match the record's peer key")]
    KeyMismatch,
    /// The signature does not verify.
    #[error("bad record signature")]
    BadSignature,
    /// `issued_at` is in the future beyond the allowed skew.
    #[error("record issued in the future")]
    NotYetValid,
    /// The record has expired.
    #[error("record expired")]
    Expired,
    /// The record is for another swarm.
    #[error("record is for another swarm")]
    WrongSwarm,
}

impl ProviderRecord {
    /// Check field invariants (not signature or time).
    pub fn validate(&self) -> Result<(), RecordError> {
        if !self.throughput_tps.is_finite()
            || self.throughput_tps < 0.0
            || self.throughput_tps > MAX_THROUGHPUT
        {
            return Err(RecordError::Invalid("throughput out of range"));
        }
        if self.free_sessions > self.max_sessions {
            return Err(RecordError::Invalid("free_sessions > max_sessions"));
        }
        if self.n_ctx_max == 0 || self.n_ctx_max > MAX_CTX {
            return Err(RecordError::Invalid("n_ctx_max out of range"));
        }
        if self.expires_at <= self.issued_at {
            return Err(RecordError::Invalid("expires_at <= issued_at"));
        }
        if self.expires_at - self.issued_at > MAX_RECORD_TTL_SECS {
            return Err(RecordError::Invalid("lifetime too long"));
        }
        Ok(())
    }
}

impl Encode for ProviderRecord {
    fn encode(&self, w: &mut Writer) {
        self.swarm_id.encode(w);
        self.peer.encode(w);
        self.manifest_id.encode(w);
        self.layers.encode(w);
        self.backend.encode(w);
        w.f32(self.throughput_tps)
            .u32(self.free_sessions)
            .u32(self.max_sessions)
            .u32(self.n_ctx_max)
            .u64(self.issued_at)
            .u64(self.expires_at)
            .u64(self.seq);
    }
}

impl Decode for ProviderRecord {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let rec = ProviderRecord {
            swarm_id: SwarmId::decode(r)?,
            peer: PeerKey::decode(r)?,
            manifest_id: ManifestId::decode(r)?,
            layers: LayerRange::decode(r)?,
            backend: Backend::decode(r)?,
            throughput_tps: r.f32("throughput_tps")?,
            free_sessions: r.u32()?,
            max_sessions: r.u32()?,
            n_ctx_max: r.u32()?,
            issued_at: r.u64()?,
            expires_at: r.u64()?,
            seq: r.u64()?,
        };
        rec.validate().map_err(|e| WireError::Invalid {
            field: "provider_record",
            reason: match e {
                RecordError::Invalid(s) => s,
                _ => "invalid",
            },
        })?;
        Ok(rec)
    }
}

/// A [`ProviderRecord`] with the provider's signature under
/// [`ANNOUNCE_CONTEXT`]. Encoding: record, then 64 signature bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct SignedProviderRecord {
    record: ProviderRecord,
    signature: [u8; SIGNATURE_LEN],
}

impl SignedProviderRecord {
    /// Validate and sign `record` with the node key matching `record.peer`.
    pub fn sign(record: ProviderRecord, key: &SigningKey) -> Result<Self, RecordError> {
        record.validate()?;
        if key.verifying_key().to_bytes() != record.peer.0 {
            return Err(RecordError::KeyMismatch);
        }
        let signature = sig::sign(key, ANNOUNCE_CONTEXT, &record.to_bytes());
        Ok(Self { record, signature })
    }

    /// The record, *unverified*. Call [`Self::verify`] before trusting it.
    pub fn record_unverified(&self) -> &ProviderRecord {
        &self.record
    }

    /// Raw signature bytes.
    pub fn signature(&self) -> &[u8; SIGNATURE_LEN] {
        &self.signature
    }

    /// Verify signature, swarm and validity window at `now` (Unix seconds),
    /// allowing `skew_secs` of clock difference. Returns the record.
    ///
    /// This does not check that `peer` is a swarm member; that is the
    /// caller's job (`cs-identity` membership certificates).
    pub fn verify(
        &self,
        swarm: &SwarmId,
        now: u64,
        skew_secs: u64,
    ) -> Result<&ProviderRecord, RecordError> {
        let r = &self.record;
        r.validate()?;
        sig::verify(&r.peer.0, ANNOUNCE_CONTEXT, &r.to_bytes(), &self.signature)
            .map_err(|_| RecordError::BadSignature)?;
        if r.swarm_id != *swarm {
            return Err(RecordError::WrongSwarm);
        }
        if r.issued_at > now.saturating_add(skew_secs) {
            return Err(RecordError::NotYetValid);
        }
        if now >= r.expires_at.saturating_add(skew_secs) {
            return Err(RecordError::Expired);
        }
        Ok(r)
    }
}

impl Encode for SignedProviderRecord {
    fn encode(&self, w: &mut Writer) {
        self.record.encode(w);
        w.raw(&self.signature);
    }
}

impl Decode for SignedProviderRecord {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let record = ProviderRecord::decode(r)?;
        let signature = r.array()?;
        Ok(Self { record, signature })
    }
}

/// Minimum encoded size of a signed record, used to bound counts.
const SIGNED_RECORD_MIN: usize = 32 * 3 + 8 + 1 + 4 * 4 + 8 * 3 + SIGNATURE_LEN;

fn encode_records(w: &mut Writer, records: &[SignedProviderRecord]) {
    w.count(records.len());
    for rec in records {
        rec.encode(w);
    }
}

fn decode_records(r: &mut Reader<'_>) -> WireResult<Vec<SignedProviderRecord>> {
    let n = r.count("records", MAX_RECORDS, SIGNED_RECORD_MIN)?;
    (0..n).map(|_| SignedProviderRecord::decode(r)).collect()
}

/// Requests on `/compushare/2/announce`.
#[derive(Debug, Clone, PartialEq)]
pub enum AnnounceRequest {
    /// Tag 1: ask the peer for its current records, optionally only for one
    /// manifest. Body: `option<manifest_id>`.
    Query {
        /// Restrict to this manifest.
        manifest_id: Option<ManifestId>,
    },
    /// Tag 2: push the sender's own records. Body: `u32 n`, records.
    Push(Vec<SignedProviderRecord>),
}

/// Responses on `/compushare/2/announce`.
#[derive(Debug, Clone, PartialEq)]
pub enum AnnounceResponse {
    /// Tag 1: the responder's records.
    Records(Vec<SignedProviderRecord>),
    /// Tag 2: push accepted.
    Ack,
    /// Tag 255: failure.
    Error(ErrorMsg),
}

impl Encode for AnnounceRequest {
    fn encode(&self, w: &mut Writer) {
        match self {
            AnnounceRequest::Query { manifest_id } => {
                w.u8(1);
                match manifest_id {
                    Some(id) => {
                        w.bool(true);
                        id.encode(w);
                    }
                    None => {
                        w.bool(false);
                    }
                }
            }
            AnnounceRequest::Push(recs) => {
                w.u8(2);
                encode_records(w, recs);
            }
        }
    }
}

impl Decode for AnnounceRequest {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => {
                let manifest_id = if r.bool("manifest_id.present")? {
                    Some(ManifestId::decode(r)?)
                } else {
                    None
                };
                Ok(AnnounceRequest::Query { manifest_id })
            }
            2 => Ok(AnnounceRequest::Push(decode_records(r)?)),
            t => Err(WireError::UnknownVariant {
                field: "announce_request.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Encode for AnnounceResponse {
    fn encode(&self, w: &mut Writer) {
        match self {
            AnnounceResponse::Records(recs) => {
                w.u8(1);
                encode_records(w, recs);
            }
            AnnounceResponse::Ack => {
                w.u8(2);
            }
            AnnounceResponse::Error(e) => {
                w.u8(255);
                e.encode(w);
            }
        }
    }
}

impl Decode for AnnounceResponse {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => Ok(AnnounceResponse::Records(decode_records(r)?)),
            2 => Ok(AnnounceResponse::Ack),
            255 => Ok(AnnounceResponse::Error(ErrorMsg::decode(r)?)),
            t => Err(WireError::UnknownVariant {
                field: "announce_response.tag",
                value: u64::from(t),
            }),
        }
    }
}

/// Frame limit for announce messages.
pub const MAX_ANNOUNCE_FRAME: usize = 8 * 1024;

impl Message for AnnounceRequest {
    const MAX_FRAME: usize = MAX_ANNOUNCE_FRAME;
}

impl Message for AnnounceResponse {
    const MAX_FRAME: usize = MAX_ANNOUNCE_FRAME;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[9u8; 32])
    }

    pub(crate) fn sample(key: &SigningKey) -> ProviderRecord {
        ProviderRecord {
            swarm_id: SwarmId([1; 32]),
            peer: PeerKey(key.verifying_key().to_bytes()),
            manifest_id: ManifestId([2; 32]),
            layers: LayerRange::new(0, 16).unwrap(),
            backend: Backend::Cuda,
            throughput_tps: 42.5,
            free_sessions: 3,
            max_sessions: 4,
            n_ctx_max: 4096,
            issued_at: 1000,
            expires_at: 1600,
            seq: 7,
        }
    }

    #[test]
    fn sign_verify_round_trip() {
        let k = key();
        let s = SignedProviderRecord::sign(sample(&k), &k).unwrap();
        let d = SignedProviderRecord::from_bytes(&s.to_bytes()).unwrap();
        assert_eq!(d, s);
        assert!(d.verify(&SwarmId([1; 32]), 1100, 30).is_ok());
    }

    #[test]
    fn wrong_key_cannot_sign() {
        let k = key();
        let other = SigningKey::from_bytes(&[3u8; 32]);
        assert_eq!(
            SignedProviderRecord::sign(sample(&k), &other),
            Err(RecordError::KeyMismatch)
        );
    }

    #[test]
    fn expired_and_future_and_wrong_swarm_rejected() {
        let k = key();
        let s = SignedProviderRecord::sign(sample(&k), &k).unwrap();
        let sw = SwarmId([1; 32]);
        assert_eq!(s.verify(&sw, 1600, 0), Err(RecordError::Expired));
        assert_eq!(s.verify(&sw, 900, 30), Err(RecordError::NotYetValid));
        assert_eq!(
            s.verify(&SwarmId([0; 32]), 1100, 0),
            Err(RecordError::WrongSwarm)
        );
    }

    #[test]
    fn tampered_record_rejected() {
        let k = key();
        let s = SignedProviderRecord::sign(sample(&k), &k).unwrap();
        let mut b = s.to_bytes();
        // Flip a byte in free_sessions (offset 32*3+8+1+4).
        b[32 * 3 + 8 + 1 + 4] ^= 1;
        let d = SignedProviderRecord::from_bytes(&b).unwrap();
        assert_eq!(
            d.verify(&SwarmId([1; 32]), 1100, 0),
            Err(RecordError::BadSignature)
        );
    }

    #[test]
    fn overlong_ttl_rejected() {
        let k = key();
        let mut r = sample(&k);
        r.expires_at = r.issued_at + MAX_RECORD_TTL_SECS + 1;
        assert!(matches!(
            SignedProviderRecord::sign(r, &k),
            Err(RecordError::Invalid(_))
        ));
    }

    #[test]
    fn too_many_records_rejected() {
        let k = key();
        let s = SignedProviderRecord::sign(sample(&k), &k).unwrap();
        let msg = AnnounceResponse::Records(vec![s; MAX_RECORDS + 1]);
        assert!(AnnounceResponse::from_bytes(&msg.to_bytes()).is_err());
    }

    #[test]
    fn max_records_fit_in_frame() {
        let k = key();
        let s = SignedProviderRecord::sign(sample(&k), &k).unwrap();
        let msg = AnnounceRequest::Push(vec![s; MAX_RECORDS]);
        assert!(msg.to_bytes().len() <= MAX_ANNOUNCE_FRAME);
    }
}
