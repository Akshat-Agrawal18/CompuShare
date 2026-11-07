//! Fuzz the engine pipe codec: headers, requests and responses.
#![no_main]

use cs_engine_host::codec::{self, HEADER_LEN, LoadMode, Request, Response};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() >= HEADER_LEN {
        let mut hb = [0u8; HEADER_LEN];
        hb.copy_from_slice(&data[..HEADER_LEN]);
        let _ = codec::decode_header(&hb, codec::DEFAULT_MAX_FRAME);
    }
    let Some((t, payload)) = data.split_first_chunk::<2>() else { return };
    let t = u16::from_le_bytes(*t);
    if let Ok(r) = Response::decode(t, payload) {
        assert_eq!(r.encode_payload(), payload);
    }
    if let Ok(r) = Request::decode(t, payload, 1 << 20) {
        // Head-mode LOAD ignores layer_start/layer_end (per the doc), so it
        // is the one request without a unique encoding.
        let head_load = matches!(&r, Request::Load(p) if p.mode == LoadMode::Head);
        if !head_load {
            assert_eq!(r.encode_payload(), payload);
        }
    }
});
