//! Fuzz the /compushare/2/session decoders: no panics, canonical re-encoding.
#![no_main]

use cs_proto::session::{SessionRequest, SessionResponse};
use cs_proto::frame::decode_frame;
use cs_proto::{Decode, Encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = SessionRequest::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    if let Ok(m) = SessionResponse::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    let _ = decode_frame::<SessionRequest>(data);
    let _ = decode_frame::<SessionResponse>(data);
});
