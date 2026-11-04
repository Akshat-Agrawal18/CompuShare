//! Fuzz the signed-manifest decoder: no panics, canonical re-encoding.
#![no_main]

use cs_models::{Manifest, SignedManifest};
use cs_proto::{Decode, Encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = Manifest::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
        let _ = m.id();
    }
    if let Ok(m) = SignedManifest::decode_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
});
