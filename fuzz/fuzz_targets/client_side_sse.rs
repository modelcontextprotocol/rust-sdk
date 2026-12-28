//! Feeds arbitrary bytes to the size-limited SSE parser of the HTTP client, once
//! whole and once split into chunks.
//!
//! The first byte selects the chunk size and the second the maximum event size.
//! Both runs must yield the same events and errors.
#![no_main]

use std::convert::Infallible;

use bytes::Bytes;
use futures::{StreamExt, executor::block_on, stream};
use libfuzzer_sys::fuzz_target;
use rmcp::transport::common::client_side_sse::fuzz_bounded_sse_stream;

fuzz_target!(|data: &[u8]| {
    let [chunk, max_event_size, input @ ..] = data else {
        return;
    };
    let chunk = usize::from(*chunk).max(1);
    let max_event_size = usize::from(*max_event_size).max(1);

    let whole = parse([input], max_event_size);
    let chunked = parse(input.chunks(chunk), max_event_size);
    assert_eq!(
        whole, chunked,
        "chunk boundaries must not change the result"
    );
});

fn parse<'a>(chunks: impl IntoIterator<Item = &'a [u8]>, max_event_size: usize) -> Vec<String> {
    let chunks: Vec<_> = chunks
        .into_iter()
        .map(|chunk| Ok::<_, Infallible>(Bytes::copy_from_slice(chunk)))
        .collect();
    block_on(
        fuzz_bounded_sse_stream(stream::iter(chunks), max_event_size)
            .map(|event| format!("{event:?}"))
            .collect(),
    )
}
