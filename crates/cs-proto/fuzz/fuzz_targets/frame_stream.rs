//! Fuzz async framing over a byte stream: read messages until error.
#![no_main]

use cs_proto::announce::AnnounceRequest;
use cs_proto::chunk::ChunkResponse;
use cs_proto::forward::ForwardRequest;
use cs_proto::frame::{FrameError, read_message};
use futures::executor::block_on;
use futures::io::Cursor;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    block_on(async {
        let mut c = Cursor::new(data);
        for _ in 0..64 {
            let r = match data.first().map(|b| b % 3) {
                Some(0) => read_message::<ForwardRequest, _>(&mut c).await.map(drop),
                Some(1) => read_message::<ChunkResponse, _>(&mut c).await.map(drop),
                _ => read_message::<AnnounceRequest, _>(&mut c).await.map(drop),
            };
            if matches!(r, Err(FrameError::Closed | FrameError::Io(_))) {
                break;
            }
        }
    });
});
