//! A progress write abandoned mid-flush (follow-up to #1548/#1549).
//!
//! Over the stdio transport (`AsyncRwTransport`) with a 64-byte output pipe, a progress frame longer
//! than the pipe is accepted by the transport's writer and partly written. The peer then cancels the
//! request, so the service loop abandons that write. Nothing else is written for the session; the
//! client closes its input, the server shuts down, and the client reads everything the server wrote.
//! Every line it reads must be a whole JSON message: the progress frame either reaches it whole or
//! not at all.
#![cfg(feature = "server")]

use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CancelledNotificationParam,
        ClientCapabilities, ClientJsonRpcMessage, ContentBlock, Implementation,
        InitializeRequestParams, ProgressNotificationParam, ProtocolVersion, ServerCapabilities,
        ServerConfig, ServerJsonRpcMessage,
    },
    service::{NotificationContext, RequestContext, serve_directly},
    transport::{Transport, async_rw::AsyncRwTransport},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::mpsc,
};

const WAIT: Duration = Duration::from_secs(10);

/// Emits one progress notification, then waits for the cancellation and returns.
#[derive(Clone)]
struct Server {
    cancelled: mpsc::UnboundedSender<()>,
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let token = context.meta.get_progress_token().expect("progress token");
        let _ = context
            .peer
            .notify_progress(
                ProgressNotificationParam::new(token, 1.0)
                    .with_message("a progress message longer than the sixty-four byte pipe"),
            )
            .await;
        context.ct.cancelled().await;
        Ok(CallToolResult::success(vec![ContentBlock::text("done")]).into())
    }

    async fn on_cancelled(
        &self,
        _notification: CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) {
        let _ = self.cancelled.send(());
    }
}

/// `AsyncRwTransport`, reporting when the first poll of a progress write returns `Pending`: the
/// frame is then in the writer's buffer and partly written to the full pipe.
struct Latched {
    inner: AsyncRwTransport<RoleServer, DuplexStream, DuplexStream>,
    progress_pending: mpsc::UnboundedSender<()>,
}

impl Transport<RoleServer> for Latched {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: ServerJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let value = serde_json::to_value(&item).expect("serializable message");
        let mut latch =
            (value["method"] == "notifications/progress").then(|| self.progress_pending.clone());
        let mut send = Box::pin(self.inner.send(item));
        std::future::poll_fn(move |cx| {
            let poll = send.as_mut().poll(cx);
            if let Some(latch) = latch.take()
                && poll.is_pending()
            {
                let _ = latch.send(());
            }
            poll
        })
    }

    fn receive(&mut self) -> impl Future<Output = Option<ClientJsonRpcMessage>> + Send {
        self.inner.receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// Runs a test body inside a `LocalSet`: with the `local` feature the service loop is spawned
/// with `tokio::task::spawn_local`, which needs one (as `with_probe` in
/// `test_abandoned_request_cancel.rs`); without it the body runs as before.
async fn in_local_set(body: impl Future<Output = ()>) {
    tokio::task::LocalSet::new().run_until(body).await;
}

async fn line(w: &mut DuplexStream, message: Value) {
    let mut bytes = serde_json::to_vec(&message).unwrap();
    bytes.push(b'\n');
    w.write_all(&bytes).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_abandoned_mid_flush_is_not_left_partial() {
    in_local_set(progress_abandoned_mid_flush_is_not_left_partial_body()).await;
}

async fn progress_abandoned_mid_flush_is_not_left_partial_body() {
    let (cancelled_tx, mut cancelled) = mpsc::unbounded_channel();
    let (mut client_in, server_in) = tokio::io::duplex(4096);
    let (server_out, mut client_out) = tokio::io::duplex(64);
    let (latch, mut progress_pending) = mpsc::unbounded_channel();
    let server = serve_directly::<RoleServer, _, _, _, _>(
        Server {
            cancelled: cancelled_tx,
        },
        Latched {
            inner: AsyncRwTransport::new_server(server_in, server_out),
            progress_pending: latch,
        },
        Some(
            InitializeRequestParams::new(
                ClientCapabilities::default(),
                Implementation::new("progress-flush-test", "0.0.0"),
            )
            .with_protocol_version(ProtocolVersion::V_2025_11_25),
        ),
    );
    line(
        &mut client_in,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "t", "arguments": {}, "_meta": {"progressToken": "t1"}}}),
    )
    .await;
    // The progress frame is in the writer and the 64-byte pipe is full.
    tokio::time::timeout(WAIT, progress_pending.recv())
        .await
        .expect("progress write pending in time")
        .expect("transport alive");
    line(
        &mut client_in,
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
               "params": {"requestId": 1, "reason": "stop"}}),
    )
    .await;
    tokio::time::timeout(WAIT, cancelled.recv())
        .await
        .expect("cancellation handled in time")
        .expect("server alive");
    // The client reads again, then closes its side; the server shuts down.
    let reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        client_out.read_to_end(&mut bytes).await.unwrap();
        bytes
    });
    drop(client_in);
    tokio::time::timeout(WAIT, server.waiting())
        .await
        .expect("server stops in time")
        .expect("server stops");
    let bytes = tokio::time::timeout(WAIT, reader)
        .await
        .expect("output read in time")
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        text.is_empty() || text.ends_with('\n'),
        "the output ends inside a message: {text:?}"
    );
    for l in text.lines() {
        serde_json::from_str::<Value>(l)
            .unwrap_or_else(|e| panic!("a partial message on the wire ({e}): {l:?}"));
    }
}

// Follow-up cases. Each one checks that every line the peer reads is a whole JSON message, except the
// timing case, whose peer reads nothing.

/// [`Latched`] over any writer below the codec, also reporting, in order, the end of the input
/// (`"eof"`: `receive` returned `None`), the drop of an unfinished progress send future
/// (`"progress dropped"`) and the start of `close` (`"close"`).
struct LatchedOn<W: tokio::io::AsyncWrite> {
    inner: AsyncRwTransport<RoleServer, DuplexStream, W>,
    progress_pending: mpsc::UnboundedSender<()>,
    events: mpsc::UnboundedSender<&'static str>,
}

/// Reports `"progress dropped"` when dropped before `done` is set.
struct DropGuard {
    done: bool,
    events: mpsc::UnboundedSender<&'static str>,
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.events.send("progress dropped");
        }
    }
}

impl<W> Transport<RoleServer> for LatchedOn<W>
where
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: ServerJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let value = serde_json::to_value(&item).expect("serializable message");
        let progress = value["method"] == "notifications/progress";
        let mut latch = progress.then(|| self.progress_pending.clone());
        let mut guard = progress.then(|| DropGuard {
            done: false,
            events: self.events.clone(),
        });
        let mut send = Box::pin(self.inner.send(item));
        std::future::poll_fn(move |cx| {
            let poll = send.as_mut().poll(cx);
            if let Some(latch) = latch.take()
                && poll.is_pending()
            {
                let _ = latch.send(());
            }
            if poll.is_ready()
                && let Some(guard) = guard.as_mut()
            {
                guard.done = true;
            }
            poll
        })
    }

    fn receive(&mut self) -> impl Future<Output = Option<ClientJsonRpcMessage>> + Send {
        let events = self.events.clone();
        let receive = self.inner.receive();
        async move {
            let message = receive.await;
            if message.is_none() {
                let _ = events.send("eof");
            }
            message
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let _ = self.events.send("close");
        self.inner.close()
    }
}

/// A session whose server writes through `out`: the client's input, the running server, and the
/// receivers of the progress latch and of the handled cancellation. The tool call is sent and its
/// progress write is pending when this returns.
struct Session {
    client_in: DuplexStream,
    server: rmcp::service::RunningService<RoleServer, Server>,
    cancelled: mpsc::UnboundedReceiver<()>,
    events: mpsc::UnboundedReceiver<&'static str>,
}

async fn session_on<W>(out: W) -> Session
where
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let (cancelled_tx, cancelled) = mpsc::unbounded_channel();
    let (latch, mut progress_pending) = mpsc::unbounded_channel();
    let (events_tx, events) = mpsc::unbounded_channel();
    let (mut client_in, from_client) = tokio::io::duplex(4096);
    let server = serve_directly::<RoleServer, _, _, _, _>(
        Server {
            cancelled: cancelled_tx,
        },
        LatchedOn {
            inner: AsyncRwTransport::new_server(from_client, out),
            progress_pending: latch,
            events: events_tx,
        },
        Some(
            InitializeRequestParams::new(
                ClientCapabilities::default(),
                Implementation::new("progress-flush-test", "0.0.0"),
            )
            .with_protocol_version(ProtocolVersion::V_2025_11_25),
        ),
    );
    line(
        &mut client_in,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "t", "arguments": {}, "_meta": {"progressToken": "t1"}}}),
    )
    .await;
    tokio::time::timeout(WAIT, progress_pending.recv())
        .await
        .expect("progress write pending in time")
        .expect("transport alive");
    Session {
        client_in,
        server,
        cancelled,
        events,
    }
}

async fn cancel(client_in: &mut DuplexStream) {
    line(
        client_in,
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
               "params": {"requestId": 1, "reason": "stop"}}),
    )
    .await;
}

fn assert_whole_lines(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes).into_owned();
    assert!(
        text.is_empty() || text.ends_with('\n'),
        "the output ends inside a message: {text:?}"
    );
    for l in text.lines() {
        serde_json::from_str::<Value>(l)
            .unwrap_or_else(|e| panic!("a partial message on the wire ({e}): {l:?}"));
    }
}

fn read_all(mut out: DuplexStream) -> tokio::task::JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).await.unwrap();
        bytes
    })
}

/// An `AsyncWrite` that records the bytes its writer accepted.
struct Tap<W> {
    inner: W,
    accepted: Arc<Mutex<Vec<u8>>>,
}

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Tap<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = poll {
            self.accepted.lock().unwrap().extend_from_slice(&buf[..n]);
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A buffered writer under the codec, larger than the frame (4096 bytes over the 64-byte pipe):
/// the codec hands the whole progress frame to the `BufWriter`, so the codec's own buffer is empty
/// while the `BufWriter` holds the tail it cannot write to the full pipe. Two taps establish that
/// state, above the `BufWriter` (what the codec wrote) and below it (what reached the pipe), when
/// the progress write is pending and again after the cancel is handled. A recovery that looks only
/// at the codec's buffer leaves the tail unwritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_abandoned_mid_flush_under_a_buffered_writer_is_not_left_partial() {
    in_local_set(progress_abandoned_mid_flush_under_a_buffered_writer_is_not_left_partial_body())
        .await;
}

async fn progress_abandoned_mid_flush_under_a_buffered_writer_is_not_left_partial_body() {
    let (server_out, client_out) = tokio::io::duplex(64);
    let (above, below) = (Arc::default(), Arc::default());
    let out = Tap {
        inner: tokio::io::BufWriter::with_capacity(
            4096,
            Tap {
                inner: server_out,
                accepted: Arc::clone(&below),
            },
        ),
        accepted: Arc::clone(&above),
    };
    let codec_empty_bufwriter_holds_tail = |when: &str| {
        let above: Vec<u8> = above.lock().unwrap().clone();
        let below = below.lock().unwrap().len();
        let text = String::from_utf8_lossy(&above).into_owned();
        assert!(
            text.contains("notifications/progress") && text.ends_with('\n'),
            "{when}: the codec has not handed the whole progress frame down: {text:?}"
        );
        assert!(
            below < above.len(),
            "{when}: nothing left in the BufWriter ({below} of {} bytes reached the pipe)",
            above.len()
        );
    };
    let mut s = session_on(out).await;
    codec_empty_bufwriter_holds_tail("progress write pending");
    cancel(&mut s.client_in).await;
    tokio::time::timeout(WAIT, s.cancelled.recv())
        .await
        .expect("cancellation handled in time")
        .expect("server alive");
    codec_empty_bufwriter_holds_tail("cancellation handled");
    let reader = read_all(client_out);
    drop(s.client_in);
    tokio::time::timeout(WAIT, s.server.waiting())
        .await
        .expect("server stops in time")
        .expect("server stops");
    let bytes = tokio::time::timeout(WAIT, reader)
        .await
        .expect("output read in time")
        .unwrap();
    assert_whole_lines(&bytes);
}

/// The cancel and the end of the input together, with no wait for the cancellation to be
/// handled: the frame must be completed at close whatever the order of the EOF and the abandoned
/// send's drop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_abandoned_with_eof_at_the_cancel_is_not_left_partial() {
    in_local_set(progress_abandoned_with_eof_at_the_cancel_is_not_left_partial_body()).await;
}

async fn progress_abandoned_with_eof_at_the_cancel_is_not_left_partial_body() {
    let (server_out, client_out) = tokio::io::duplex(64);
    let mut s = session_on(server_out).await;
    cancel(&mut s.client_in).await;
    drop(s.client_in);
    let reader = read_all(client_out);
    tokio::time::timeout(WAIT, s.server.waiting())
        .await
        .expect("server stops in time")
        .expect("server stops");
    let bytes = tokio::time::timeout(WAIT, reader)
        .await
        .expect("output read in time")
        .unwrap();
    assert_whole_lines(&bytes);
}

/// A peer that stops reading: the close's flush is bounded, so the server stops within the drain
/// deadline on EOF (5 s) plus `CLOSE_FLUSH_TIMEOUT` (500 ms) plus slack. Shutdown timing only: the
/// peer reads nothing, so no line is checked.
#[tokio::test(start_paused = true)]
async fn close_flush_is_bounded_when_the_peer_stops_reading() {
    in_local_set(close_flush_is_bounded_when_the_peer_stops_reading_body()).await;
}

async fn close_flush_is_bounded_when_the_peer_stops_reading_body() {
    let (server_out, client_out) = tokio::io::duplex(64);
    let mut s = session_on(server_out).await;
    cancel(&mut s.client_in).await;
    let started = tokio::time::Instant::now();
    drop(s.client_in);
    let budget = Duration::from_secs(5) + Duration::from_millis(500) + Duration::from_secs(1);
    let result = tokio::time::timeout(budget, s.server.waiting()).await;
    assert!(
        result.is_ok(),
        "the server outlived the drain deadline and the close flush ({:?})",
        started.elapsed()
    );
    result.unwrap().expect("server stops");
    println!("stopped after {:?} (virtual)", started.elapsed());
    // The peer kept its read half and never read again.
    drop(client_out);
}

/// EOF observed before the abandoned progress send is dropped, forced: the input ends while the
/// progress write is pending and no cancel is ever sent, so the loop drains with the write pending,
/// the drain deadline (5 s, paused time) drops the send future, and `close` runs after. The
/// transport's events give that order; the peer starts reading once the drop is reported, and
/// reads whole lines.
#[tokio::test(start_paused = true)]
async fn progress_dropped_after_eof_is_not_left_partial() {
    in_local_set(progress_dropped_after_eof_is_not_left_partial_body()).await;
}

async fn progress_dropped_after_eof_is_not_left_partial_body() {
    let (server_out, client_out) = tokio::io::duplex(64);
    let mut s = session_on(server_out).await;
    let started = tokio::time::Instant::now();
    drop(s.client_in);
    let mut seen = Vec::new();
    while !seen.contains(&"progress dropped") {
        let event = tokio::time::timeout(WAIT, s.events.recv())
            .await
            .expect("the progress send dropped in time")
            .expect("transport alive");
        seen.push(event);
    }
    assert_eq!(seen, ["eof", "progress dropped"], "events: {seen:?}");
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "the progress send was dropped before the drain deadline ({:?})",
        started.elapsed()
    );
    let reader = read_all(client_out);
    tokio::time::timeout(WAIT, s.server.waiting())
        .await
        .expect("server stops in time")
        .expect("server stops");
    assert_eq!(s.events.recv().await, Some("close"), "close after the drop");
    let bytes = tokio::time::timeout(WAIT, reader)
        .await
        .expect("output read in time")
        .unwrap();
    assert!(
        String::from_utf8_lossy(&bytes).contains("notifications/progress"),
        "the progress frame never reached the peer"
    );
    assert_whole_lines(&bytes);
}
