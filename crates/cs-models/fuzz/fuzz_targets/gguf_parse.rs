//! Fuzz the GGUF reader, with and without a known file length.
#![no_main]

use cs_models::gguf;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(g) = gguf::parse(data, Some(data.len() as u64)) {
        assert!(g.data_end() <= data.len() as u64);
        assert_eq!(gguf::encode_kv(&g.kv), data[g.kv_range.clone()].to_vec());
    }
    let _ = gguf::parse(data, None);
});
