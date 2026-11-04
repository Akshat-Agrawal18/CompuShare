//! Decoders never panic on garbage; decoded values re-encode identically.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cs_identity::{
    InviteToken, Keypair, PreSharedKey, RevocationList, Role, SignedCert, SignedRevocationList,
    SwarmAuthority,
};
use cs_proto::{Decode, Encode};
use proptest::prelude::*;

fn canonical<T: Decode + Encode>(b: &[u8]) {
    if let Ok(v) = T::from_bytes(b) {
        assert_eq!(v.to_bytes(), b);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn garbage(bytes in prop::collection::vec(any::<u8>(), 0..400), s in ".{0,200}") {
        canonical::<SignedCert>(&bytes);
        canonical::<SignedRevocationList>(&bytes);
        canonical::<RevocationList>(&bytes);
        canonical::<InviteToken>(&bytes);
        let _ = InviteToken::from_text(&s);
        let _ = PreSharedKey::from_pnet_str(&s);
    }

    #[test]
    fn cert_round_trip_and_bit_flips(seed in any::<[u8; 32]>(), role in 1u8..=3, nb in 0u64..1_000_000,
                                     len in 1u64..1_000_000, serial in any::<u64>(),
                                     idx in any::<prop::sample::Index>(), xor in 1u8..=255) {
        let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
        let subject = Keypair::from_seed(&seed).public_key();
        let c = auth.issue(subject, Role::from_u8(role).unwrap(), nb, nb + len, serial).unwrap();
        let b = c.to_bytes();
        let back = SignedCert::from_bytes(&b).unwrap();
        prop_assert!(auth.anchor().verify_cert(&back, nb, 0, None).is_ok());
        let mut m = b.clone();
        let i = idx.index(m.len());
        m[i] ^= xor;
        // Any single flipped byte either fails to decode or fails to verify.
        if let Ok(t) = SignedCert::from_bytes(&m) {
            prop_assert!(auth.anchor().verify_cert(&t, nb, u64::MAX / 4, None).is_err());
        }
    }
}
