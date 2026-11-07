//! Fuzz the /compushare/2/announce decoders: no panics, canonical re-encoding.
#![no_main]

use cs_proto::announce::{AnnounceRequest, AnnounceResponse};
use cs_proto::frame::decode_frame;
use cs_proto::{Decode, Encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = AnnounceRequest::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    if let Ok(m) = AnnounceResponse::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    let _ = decode_frame::<AnnounceRequest>(data);
    let _ = decode_frame::<AnnounceResponse>(data);
});
