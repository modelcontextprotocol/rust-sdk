//! Feeds arbitrary bytes, split into chunks, to the newline-delimited stdio codec.
//!
//! The first byte selects the chunk size and the second the maximum line length,
//! so partial reads and the discard path after an oversized line are exercised.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rmcp::{model::ClientJsonRpcMessage, transport::async_rw::JsonRpcMessageCodec};
use tokio_util::{bytes::BytesMut, codec::Decoder};

fuzz_target!(|data: &[u8]| {
    let [chunk, max_length, input @ ..] = data else {
        return;
    };
    let chunk = usize::from(*chunk).max(1);
    let max_length = usize::from(*max_length).max(1);
    let mut codec = JsonRpcMessageCodec::<ClientJsonRpcMessage>::new_with_max_length(max_length);
    let mut buffer = BytesMut::new();

    for part in input.chunks(chunk) {
        buffer.extend_from_slice(part);
        drain(&mut codec, &mut buffer, false);
    }
    drain(&mut codec, &mut buffer, true);
});

fn drain(codec: &mut JsonRpcMessageCodec<ClientJsonRpcMessage>, buffer: &mut BytesMut, eof: bool) {
    // A skipped non-standard line also returns `Ok(None)`, and an error may only
    // switch the codec into discard mode, so stop after two calls in a row that
    // leave the buffer unchanged.
    let mut stalled = false;
    while !buffer.is_empty() {
        let before = buffer.len();
        let result = if eof {
            codec.decode_eof(buffer)
        } else {
            codec.decode(buffer)
        };
        if let Ok(Some(_)) = result {
            assert!(buffer.len() < before, "decode must consume input");
        }
        if buffer.len() == before {
            if stalled {
                break;
            }
            stalled = true;
        } else {
            stalled = false;
        }
    }
}
