//! Fuzz the /compushare/2/relay decoders: no panics, canonical re-encoding.
#![no_main]

use cs_proto::relay::{RelayRequest, RelayResponse};
use cs_proto::frame::decode_frame;
use cs_proto::{Decode, Encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = RelayRequest::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    if let Ok(m) = RelayResponse::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    let _ = decode_frame::<RelayRequest>(data);
    let _ = decode_frame::<RelayResponse>(data);
});
