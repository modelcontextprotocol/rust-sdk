//! Feeds arbitrary bytes, split into chunks, to `AsyncRwTransport::receive`, the
//! read path of the stdio transport.
//!
//! The first byte selects the chunk size and the second the maximum line length,
//! so lines split across reads and the recovery of a request id from the prefix
//! of an oversized line can be reached.
#![no_main]

use std::{
    io,
    pin::Pin,
    sync::LazyLock,
    task::{Context, Poll},
};

use libfuzzer_sys::fuzz_target;
use rmcp::{
    RoleServer,
    transport::{Transport, async_rw::AsyncRwTransport},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    runtime::{Builder, Runtime},
};

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    Builder::new_current_thread()
        .build()
        .expect("runtime must build")
});

struct ChunkedReader {
    data: Vec<u8>,
    position: usize,
    chunk: usize,
}

impl AsyncRead for ChunkedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = self.position;
        let end = self
            .data
            .len()
            .min(start + self.chunk)
            .min(start + buf.remaining());
        buf.put_slice(&self.data[start..end]);
        self.position = end;
        Poll::Ready(Ok(()))
    }
}

fuzz_target!(|data: &[u8]| {
    let [chunk, max_length, input @ ..] = data else {
        return;
    };
    let reader = ChunkedReader {
        data: input.to_vec(),
        position: 0,
        chunk: usize::from(*chunk).max(1),
    };
    let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(reader, tokio::io::sink())
        .with_max_line_length(usize::from(*max_length).max(1));
    RUNTIME.block_on(async { while transport.receive().await.is_some() {} });
});
