//! Fuzz the /compushare/2/forward decoders: no panics, canonical re-encoding.
#![no_main]

use cs_proto::forward::{ForwardRequest, ForwardResponse};
use cs_proto::frame::decode_frame;
use cs_proto::{Decode, Encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = ForwardRequest::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    if let Ok(m) = ForwardResponse::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    let _ = decode_frame::<ForwardRequest>(data);
    let _ = decode_frame::<ForwardResponse>(data);
});
