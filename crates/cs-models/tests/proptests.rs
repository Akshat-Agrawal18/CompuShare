//! GGUF reader and manifest decoder robustness.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cs_models::gguf::{self, GgmlType, GgufBuilder, Value};
use cs_models::{Manifest, SignedManifest};
use cs_proto::{Decode, Encode};
use proptest::prelude::*;

fn arb_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        any::<u8>().prop_map(Value::U8),
        any::<i32>().prop_map(Value::I32),
        any::<u64>().prop_map(Value::U64),
        any::<bool>().prop_map(Value::Bool),
        "[a-z]{0,12}".prop_map(Value::String),
        prop::collection::vec(any::<u32>().prop_map(Value::U32), 0..5)
            .prop_map(|v| Value::Array(4, v)),
        prop::collection::vec("[a-z]{0,5}".prop_map(Value::String), 0..5)
            .prop_map(|v| Value::Array(8, v)),
    ]
}

fn arb_gguf() -> impl Strategy<Value = Vec<u8>> {
    (
        prop::collection::btree_map("[a-z.]{1,12}", arb_value(), 0..6),
        prop::collection::vec((1u64..9, 1u64..4, any::<bool>()), 0..6),
        prop::sample::select(vec![None, Some(8u32), Some(32), Some(64)]),
    )
        .prop_map(|(kv, ts, align)| {
            let mut b = GgufBuilder::new();
            for (k, v) in kv {
                if k != "general.alignment" {
                    b = b.kv(&k, v);
                }
            }
            if let Some(a) = align {
                b = b.alignment(a);
            }
            for (i, (ne0, ne1, f16)) in ts.into_iter().enumerate() {
                let (ty, es) = if f16 {
                    (GgmlType::F16, 2)
                } else {
                    (GgmlType::F32, 4)
                };
                b = b.tensor(
                    &format!("t{i}"),
                    ty,
                    &[ne0, ne1],
                    vec![i as u8; (ne0 * ne1 * es) as usize],
                );
            }
            b.build().unwrap()
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn generated_files_parse(b in arb_gguf()) {
        let g = gguf::parse(&b, Some(b.len() as u64)).unwrap();
        prop_assert_eq!(g.data_offset % u64::from(g.alignment), 0);
        prop_assert!(g.data_end() <= b.len() as u64);
        // The raw KV range re-encodes from the parsed values exactly.
        prop_assert_eq!(gguf::encode_kv(&g.kv), b[g.kv_range.clone()].to_vec());
    }

    #[test]
    fn mutated_files_never_panic(b in arb_gguf(), idx in any::<prop::sample::Index>(), xor in 1u8..=255,
                                 cut in any::<prop::sample::Index>()) {
        let mut m = b.clone();
        let i = idx.index(m.len());
        m[i] ^= xor;
        if let Ok(g) = gguf::parse(&m, Some(m.len() as u64)) {
            prop_assert!(g.data_end() <= m.len() as u64);
        }
        let c = cut.index(b.len());
        let _ = gguf::parse(&b[..c], None);
    }

    #[test]
    fn garbage_never_panics(b in prop::collection::vec(any::<u8>(), 0..300)) {
        let _ = gguf::parse(&b, None);
        let mut with_magic = b"GGUF\x03\x00\x00\x00".to_vec();
        with_magic.extend_from_slice(&b);
        let _ = gguf::parse(&with_magic, Some(with_magic.len() as u64));
        if let Ok(m) = Manifest::from_bytes(&b) {
            prop_assert_eq!(m.to_bytes(), b.clone());
        }
        let _ = SignedManifest::decode_bytes(&b);
    }
}
