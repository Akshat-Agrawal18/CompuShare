//! Fuzz the /compushare/2/chunk decoders: no panics, canonical re-encoding.
#![no_main]

use cs_proto::chunk::{ChunkRequest, ChunkResponse};
use cs_proto::frame::decode_frame;
use cs_proto::{Decode, Encode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = ChunkRequest::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    if let Ok(m) = ChunkResponse::from_bytes(data) {
        assert_eq!(m.to_bytes(), data);
    }
    let _ = decode_frame::<ChunkRequest>(data);
    let _ = decode_frame::<ChunkResponse>(data);
});
