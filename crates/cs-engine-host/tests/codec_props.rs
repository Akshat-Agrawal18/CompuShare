//! Property tests for the engine frame codec.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cs_engine_host::codec::{
    self, EngineErrorCode, HEADER_LEN, HelloInfo, LoadMode, LoadParams, Logits, ModelInfo, Request,
    Response, Stats,
};
use cs_proto::{DType, Tensor};
use proptest::prelude::*;

fn arb_tensor() -> impl Strategy<Value = Tensor> {
    (any::<bool>(), 1u32..4, 1u32..6).prop_flat_map(|(f16, t, e)| {
        let n = (t * e) as usize;
        if f16 {
            prop::collection::vec(any::<u16>().prop_map(|v| v & 0xbbff), n)
                .prop_map(move |v| {
                    Tensor::new(
                        DType::F16,
                        t,
                        e,
                        v.iter().flat_map(|x| x.to_le_bytes()).collect(),
                    )
                    .unwrap()
                })
                .boxed()
        } else {
            prop::collection::vec(-1e3f32..1e3, n)
                .prop_map(move |v| Tensor::from_f32(t, e, &v).unwrap())
                .boxed()
        }
    })
}

fn arb_request() -> impl Strategy<Value = Request> {
    prop_oneof![
        Just(Request::Hello),
        Just(Request::Stats),
        Just(Request::Shutdown),
        (
            any::<bool>(),
            0u32..10,
            1u32..10,
            any::<u32>(),
            any::<u64>(),
            "[a-z/]{0,20}"
        )
            .prop_map(|(head, s, l, c, b, p)| Request::Load(LoadParams {
                mode: if head {
                    LoadMode::Head
                } else {
                    LoadMode::Blocks {
                        layer_start: s,
                        layer_end: s + l,
                    }
                },
                n_ctx_max: c,
                n_threads: 0,
                max_sessions: 3,
                kv_budget_bytes: b,
                model_path: p,
            })),
        (any::<bool>(), any::<bool>(), ".{0,30}").prop_map(|(a, p, text)| Request::Tokenize {
            add_bos: a,
            parse_special: p,
            text
        }),
        prop::collection::vec(any::<i32>(), 0..10).prop_map(Request::Detokenize),
        prop::collection::vec(any::<i32>(), 0..10).prop_map(Request::Embed),
        (any::<[u8; 16]>(), any::<u32>())
            .prop_map(|(id, n_ctx)| Request::OpenSession { id, n_ctx }),
        (any::<[u8; 16]>(), any::<u32>(), arb_tensor())
            .prop_map(|(id, pos, tensor)| Request::Forward { id, pos, tensor }),
        (any::<bool>(), arb_tensor())
            .prop_map(|(only_last, tensor)| Request::Logits { only_last, tensor }),
        any::<[u8; 16]>().prop_map(Request::CloseSession),
    ]
}

fn arb_response() -> impl Strategy<Value = Response> {
    prop_oneof![
        Just(Response::Ok),
        prop::collection::vec("[a-z]{0,8}", 0..4).prop_map(|backends| Response::HelloOk(
            HelloInfo {
                protocol_version: 1,
                engine_version: "e".into(),
                llama_cpp_version: "l".into(),
                backends,
            }
        )),
        (any::<u32>(), any::<i32>(), any::<u64>()).prop_map(|(n, b, w)| Response::LoadOk(
            ModelInfo {
                arch: "llama".into(),
                n_layer: n,
                n_embd: n,
                n_head: 1,
                n_head_kv: 1,
                n_ff: 2,
                n_vocab: 3,
                n_ctx_train: 4,
                bos: b,
                eos: -b,
                weights_bytes: w,
            }
        )),
        prop::collection::vec(any::<i32>(), 0..10).prop_map(Response::Tokens),
        prop::collection::vec(any::<u8>(), 0..20).prop_map(Response::Text),
        arb_tensor().prop_map(Response::Tensor),
        (1u32..3, 1u32..5).prop_flat_map(|(r, v)| prop::collection::vec(
            -1e3f32..1e3,
            (r * v) as usize
        )
        .prop_map(move |values| Response::LogitsOk(Logits {
            n_rows: r,
            n_vocab: v,
            values
        }))),
        (any::<u32>(), any::<u64>()).prop_map(|(s, b)| Response::StatsOk(Stats {
            sessions: s,
            kv_bytes_used: b,
            kv_bytes_budget: b,
            requests_served: b
        })),
        (1u32..=7, ".{0,20}").prop_map(|(c, message)| Response::Error {
            code: EngineErrorCode::from_u32(c).unwrap(),
            message,
        }),
    ]
}

fn split(frame: &[u8]) -> (codec::Header, &[u8]) {
    let hb: [u8; HEADER_LEN] = frame[..HEADER_LEN].try_into().unwrap();
    (
        codec::decode_header(&hb, u32::MAX).unwrap(),
        &frame[HEADER_LEN..],
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn requests_round_trip(r in arb_request(), id in any::<u64>()) {
        let f = r.encode_frame(id);
        let (h, p) = split(&f);
        prop_assert_eq!(h.request_id, id);
        prop_assert_eq!(h.payload_len as usize, p.len());
        prop_assert_eq!(Request::decode(h.msg_type, p, 1 << 20).unwrap(), r);
    }

    #[test]
    fn responses_round_trip(r in arb_response(), id in any::<u64>()) {
        let f = r.encode_frame(id);
        let (h, p) = split(&f);
        prop_assert_eq!(Response::decode(h.msg_type, p).unwrap(), r);
    }

    #[test]
    fn decoded_garbage_reencodes_identically(t in any::<u16>(), p in prop::collection::vec(any::<u8>(), 0..200)) {
        if let Ok(r) = Response::decode(t, &p) {
            // NaN cannot appear (rejected), so encodings are canonical.
            prop_assert_eq!(r.encode_payload(), p.clone());
        }
        if let Ok(r) = Request::decode(t, &p, 1 << 20) {
            // Head-mode LOAD ignores its layer fields, per the doc.
            if !matches!(&r, Request::Load(lp) if lp.mode == LoadMode::Head) {
                prop_assert_eq!(r.encode_payload(), p);
            }
        }
    }

    #[test]
    fn mutated_frames_never_panic(r in arb_response(), idx in any::<prop::sample::Index>(), xor in 1u8..=255) {
        let mut f = r.encode_frame(7);
        let i = idx.index(f.len());
        f[i] ^= xor;
        let hb: [u8; HEADER_LEN] = f[..HEADER_LEN].try_into().unwrap();
        if let Ok(h) = codec::decode_header(&hb, 1 << 20) {
            let _ = Response::decode(h.msg_type, &f[HEADER_LEN..]);
        }
    }

    #[test]
    fn trailing_byte_always_rejected(r in arb_response()) {
        let mut p = r.encode_payload();
        p.push(0);
        prop_assert!(Response::decode(r.msg_type() as u16, &p).is_err());
    }
}
