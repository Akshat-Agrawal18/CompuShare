//! Property tests: every message round-trips, decoders never panic on
//! garbage, and whatever decodes re-encodes to the identical bytes
//! (canonical encoding).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cs_proto::announce::{AnnounceRequest, AnnounceResponse, ProviderRecord, SignedProviderRecord};
use cs_proto::chunk::{ChunkRequest, ChunkResponse, ChunkTarget};
use cs_proto::ed25519_dalek::SigningKey;
use cs_proto::forward::{ForwardRequest, ForwardResponse};
use cs_proto::frame::{Message, decode_frame, encode_frame};
use cs_proto::session::{SessionRequest, SessionResponse};
use cs_proto::{
    Backend, DType, Decode, Encode, ErrorCode, ErrorMsg, LayerRange, ManifestId, PeerKey,
    SessionId, SwarmId, Tensor,
};
use proptest::prelude::*;

fn arb_error() -> impl Strategy<Value = ErrorMsg> {
    (1u16..=11, "[a-z ]{0,40}").prop_map(|(c, m)| ErrorMsg::new(ErrorCode::from_u16(c).unwrap(), m))
}

fn arb_range() -> impl Strategy<Value = LayerRange> {
    (0u32..200, 1u32..50).prop_map(|(s, l)| LayerRange::new(s, s + l).unwrap())
}

fn arb_tensor() -> impl Strategy<Value = Tensor> {
    (any::<bool>(), 1u32..4, 1u32..8).prop_flat_map(|(f16, t, e)| {
        let n = (t * e) as usize;
        if f16 {
            // Finite f16: keep exponent below all-ones.
            prop::collection::vec(any::<u16>().prop_map(|v| v & 0xbbff), n)
                .prop_map(move |v| {
                    let data = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                    Tensor::new(DType::F16, t, e, data).unwrap()
                })
                .boxed()
        } else {
            prop::collection::vec(-1.0e6f32..1.0e6, n)
                .prop_map(move |v| Tensor::from_f32(t, e, &v).unwrap())
                .boxed()
        }
    })
}

fn arb_signed_record() -> impl Strategy<Value = SignedProviderRecord> {
    (
        any::<[u8; 32]>(),
        any::<[u8; 32]>(),
        arb_range(),
        0u8..5,
        0.0f32..1000.0,
        (0u32..10, 0u32..10),
        1u32..100_000,
        (0u64..1_000_000, 1u64..3600, any::<u64>()),
    )
        .prop_map(
            |(seed, mid, layers, be, tps, (a, b), nctx, (iss, ttl, seq))| {
                let key = SigningKey::from_bytes(&seed);
                let rec = ProviderRecord {
                    swarm_id: SwarmId([3; 32]),
                    peer: PeerKey(key.verifying_key().to_bytes()),
                    manifest_id: ManifestId(mid),
                    layers,
                    backend: Backend::from_u8(be).unwrap(),
                    throughput_tps: tps,
                    free_sessions: a.min(b),
                    max_sessions: a.max(b),
                    n_ctx_max: nctx,
                    issued_at: iss,
                    expires_at: iss + ttl,
                    seq,
                };
                SignedProviderRecord::sign(rec, &key).unwrap()
            },
        )
}

fn round_trip<M: Message + PartialEq + std::fmt::Debug>(m: &M) {
    let f = encode_frame(m).unwrap();
    assert_eq!(&decode_frame::<M>(&f).unwrap(), m);
}

fn canonical<M: Message>(bytes: &[u8]) {
    if let Ok(m) = M::from_bytes(bytes) {
        assert_eq!(
            m.to_bytes(),
            bytes,
            "decoded value must re-encode identically"
        );
    }
    let _ = decode_frame::<M>(bytes);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn announce_round_trip(recs in prop::collection::vec(arb_signed_record(), 0..4),
                           mid in prop::option::of(any::<[u8; 32]>()), e in arb_error()) {
        round_trip(&AnnounceRequest::Push(recs.clone()));
        round_trip(&AnnounceRequest::Query { manifest_id: mid.map(ManifestId) });
        round_trip(&AnnounceResponse::Records(recs));
        round_trip(&AnnounceResponse::Ack);
        round_trip(&AnnounceResponse::Error(e));
    }

    #[test]
    fn signed_records_verify(r in arb_signed_record()) {
        let rec = r.record_unverified().clone();
        prop_assert!(r.verify(&SwarmId([3; 32]), rec.issued_at, 0).is_ok());
    }

    #[test]
    fn session_round_trip(mid in any::<[u8; 32]>(), layers in arb_range(), n_ctx in 1u32..100_000,
                          f16 in any::<bool>(), sid in any::<[u8; 16]>(), idle in any::<u32>(),
                          e in arb_error()) {
        let dtype = if f16 { DType::F16 } else { DType::F32 };
        round_trip(&SessionRequest::Open { manifest_id: ManifestId(mid), layers, n_ctx, dtype });
        round_trip(&SessionRequest::Close { session_id: SessionId(sid) });
        round_trip(&SessionResponse::Opened { session_id: SessionId(sid), n_ctx, idle_timeout_ms: idle });
        round_trip(&SessionResponse::Closed { session_id: SessionId(sid) });
        round_trip(&SessionResponse::Error(e));
    }

    #[test]
    fn forward_round_trip(sid in any::<[u8; 16]>(), step in any::<u64>(), pos in 0u32..1_000_000,
                          t in arb_tensor(), e in arb_error()) {
        round_trip(&ForwardRequest { session_id: SessionId(sid), step, pos, tensor: t.clone() });
        round_trip(&ForwardResponse::Ok { step, tensor: t });
        round_trip(&ForwardResponse::Error(e));
    }

    #[test]
    fn chunk_round_trip(mid in any::<[u8; 32]>(), name in prop::option::of("[a-z0-9._]{1,60}"),
                        off in 0u64..(1 << 40), len in 1u32..=cs_proto::chunk::MAX_CHUNK_LEN,
                        data in prop::collection::vec(any::<u8>(), 1..64), e in arb_error()) {
        let target = name.map_or(ChunkTarget::Header, ChunkTarget::Tensor);
        round_trip(&ChunkRequest { manifest_id: ManifestId(mid), target, offset: off, len });
        round_trip(&ChunkResponse::Data(data));
        round_trip(&ChunkResponse::Error(e));
    }

    #[test]
    fn garbage_never_panics_and_is_canonical(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        canonical::<AnnounceRequest>(&bytes);
        canonical::<AnnounceResponse>(&bytes);
        canonical::<SessionRequest>(&bytes);
        canonical::<SessionResponse>(&bytes);
        canonical::<ForwardRequest>(&bytes);
        canonical::<ForwardResponse>(&bytes);
        canonical::<ChunkRequest>(&bytes);
        canonical::<ChunkResponse>(&bytes);
        let _ = Tensor::from_bytes(&bytes);
        let _ = SignedProviderRecord::from_bytes(&bytes);
    }

    #[test]
    fn mutated_valid_messages_never_panic(t in arb_tensor(), idx in any::<prop::sample::Index>(), xor in 1u8..=255) {
        let m = ForwardRequest { session_id: SessionId([1; 16]), step: 1, pos: 0, tensor: t };
        let mut b = m.to_bytes();
        let i = idx.index(b.len());
        b[i] ^= xor;
        canonical::<ForwardRequest>(&b);
        // Truncations never decode.
        prop_assert!(ForwardRequest::from_bytes(&m.to_bytes()[..i]).is_err());
    }
}
