//! Fuzz cs-identity decoders: certificates, revocation lists, invites, PSKs.
#![no_main]

use cs_identity::{InviteToken, PreSharedKey, RevocationList, SignedCert, SignedRevocationList};
use cs_proto::{Decode, Encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(v) = SignedCert::from_bytes(data) {
        assert_eq!(v.to_bytes(), data);
    }
    if let Ok(v) = SignedRevocationList::from_bytes(data) {
        assert_eq!(v.to_bytes(), data);
    }
    if let Ok(v) = RevocationList::from_bytes(data) {
        assert_eq!(v.to_bytes(), data);
    }
    if let Ok(v) = InviteToken::from_bytes(data) {
        assert_eq!(v.to_bytes(), data);
    }
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = InviteToken::from_text(s);
        let _ = PreSharedKey::from_pnet_str(s);
    }
    let _ = cs_proto::announce::SignedProviderRecord::from_bytes(data);
    let _ = cs_proto::Tensor::from_bytes(data);
});
