use std::{
    pin::Pin,
    sync::Arc,
    task::{Poll, ready},
    time::Duration,
};

use bytes::Bytes;
use futures::{Stream, StreamExt, stream::BoxStream};
use sse_stream::{Error as SseError, Sse, SseStream};
use thiserror::Error;

use crate::model::ServerJsonRpcMessage;

pub type BoxedSseResponse = BoxStream<'static, Result<Sse, SseError>>;

/// Maximum raw size of one SSE event accepted from a remote server.
pub(crate) const DEFAULT_MAX_SSE_EVENT_SIZE: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
enum BoundedSseStreamError {
    #[error(transparent)]
    Source(Box<dyn std::error::Error + Send + Sync>),
    #[error("SSE event exceeded the maximum size of {max_size} bytes")]
    EventTooLarge { max_size: usize },
}

#[derive(Debug)]
struct SseEventSizeLimiter {
    max_size: usize,
    retained_size: usize,
    partial_line: Vec<u8>,
    first_line: bool,
    previous_was_cr: bool,
}

impl SseEventSizeLimiter {
    fn new(max_size: usize) -> Self {
        Self {
            max_size,
            retained_size: 0,
            partial_line: Vec::new(),
            first_line: true,
            previous_was_cr: false,
        }
    }

    fn observe(&mut self, chunk: &[u8], mut on_line: impl FnMut(&[u8])) -> Result<(), ()> {
        for part in chunk.split_inclusive(|&byte| matches!(byte, b'\r' | b'\n')) {
            if std::mem::take(&mut self.previous_was_cr) && part == b"\n" {
                continue;
            }

            let (bytes, complete) = match part.split_last() {
                Some((b'\r' | b'\n', bytes)) => (bytes, true),
                _ => (part, false),
            };
            // Charge the raw bytes before buffering, discarding or replacing any fields.
            let raw_len = self.partial_line.len().saturating_add(bytes.len());
            if self.retained_size.saturating_add(raw_len) > self.max_size {
                return Err(());
            }
            if !complete {
                self.partial_line.extend_from_slice(bytes);
                continue;
            }
            self.previous_was_cr = part.ends_with(b"\r");

            let mut line = bytes;
            if !self.partial_line.is_empty() {
                self.partial_line.extend_from_slice(bytes);
                line = &self.partial_line;
            }
            if std::mem::take(&mut self.first_line) {
                line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
            }
            if line.is_empty() {
                self.retained_size = 0;
            } else if !line.starts_with(b":") {
                // Count one newline per field, including those joined into multiline data.
                self.retained_size = self.retained_size.saturating_add(raw_len).saturating_add(1);
                if self.retained_size > self.max_size {
                    return Err(());
                }
            }
            on_line(line);
            self.partial_line.clear();
        }
        Ok(())
    }
}

/// sse-stream 0.2 rejects unknown and repeated fields. Forward data in order and
/// emit only the last valid event, id and retry lines at the event boundary.
#[derive(Default)]
struct SseLineNormalizer {
    event: Option<String>,
    id: Option<String>,
    retry: Option<String>,
}

impl SseLineNormalizer {
    fn push_line(&mut self, line: &[u8], output: &mut String) {
        if line.is_empty() {
            for field in [self.event.take(), self.id.take(), self.retry.take()]
                .into_iter()
                .flatten()
            {
                output.push_str(&field);
            }
            output.push('\n');
            return;
        }

        let line = String::from_utf8_lossy(line);
        let (name, value) = line.split_once(':').unwrap_or((&line, ""));
        let field = match name {
            "data" => {
                output.push_str("data:");
                output.push_str(value);
                output.push('\n');
                return;
            }
            "event" => &mut self.event,
            "id" if !value.contains('\0') => &mut self.id,
            "retry" => {
                let digits = value.strip_prefix(' ').unwrap_or(value);
                if !digits.bytes().all(|b| b.is_ascii_digit()) || digits.parse::<u64>().is_err() {
                    return;
                }
                &mut self.retry
            }
            _ => return,
        };
        // Preserve the optional space after ':' for the decoder to remove exactly once.
        *field = Some(format!("{name}:{value}\n"));
    }
}

pin_project_lite::pin_project! {
    struct BoundedSseByteStream<S> {
        #[pin]
        inner: S,
        limiter: SseEventSizeLimiter,
        normalizer: SseLineNormalizer,
        failed: bool,
    }
}

impl<S, E> Stream for BoundedSseByteStream<S>
where
    S: Stream<Item = Result<Bytes, E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    type Item = Result<Bytes, BoundedSseStreamError>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if *this.failed {
            return Poll::Ready(None);
        }

        match ready!(this.inner.as_mut().poll_next(cx)) {
            Some(Ok(chunk)) => {
                let mut output = String::new();
                let result = this.limiter.observe(&chunk, |line| {
                    this.normalizer.push_line(line, &mut output);
                });
                if result.is_err() {
                    *this.failed = true;
                    Poll::Ready(Some(Err(BoundedSseStreamError::EventTooLarge {
                        max_size: this.limiter.max_size,
                    })))
                } else {
                    Poll::Ready(Some(Ok(Bytes::from(output))))
                }
            }
            Some(Err(error)) => {
                *this.failed = true;
                Poll::Ready(Some(Err(BoundedSseStreamError::Source(Box::new(error)))))
            }
            None => Poll::Ready(None),
        }
    }
}

pub(crate) fn bounded_sse_stream<S, E>(stream: S, max_event_size: usize) -> BoxedSseResponse
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let stream = BoundedSseByteStream {
        inner: stream,
        limiter: SseEventSizeLimiter::new(max_event_size),
        normalizer: SseLineNormalizer::default(),
        failed: false,
    };
    SseStream::from_bytes_stream(stream).boxed()
}

fn is_event_too_large_error(error: &SseError) -> bool {
    matches!(
        error,
        SseError::Body(error)
            if matches!(
                error.downcast_ref::<BoundedSseStreamError>(),
                Some(BoundedSseStreamError::EventTooLarge { .. })
            )
    )
}

pub trait SseRetryPolicy: std::fmt::Debug + Send + Sync {
    fn retry(&self, current_times: usize) -> Option<Duration>;
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FixedInterval {
    pub max_times: Option<usize>,
    pub duration: Duration,
}

impl SseRetryPolicy for FixedInterval {
    fn retry(&self, current_times: usize) -> Option<Duration> {
        if let Some(max_times) = self.max_times
            && current_times >= max_times
        {
            return None;
        }
        Some(self.duration)
    }
}

impl FixedInterval {
    pub const DEFAULT_MIN_DURATION: Duration = Duration::from_millis(1000);
}

impl Default for FixedInterval {
    fn default() -> Self {
        Self {
            max_times: None,
            duration: Self::DEFAULT_MIN_DURATION,
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExponentialBackoff {
    pub max_times: Option<usize>,
    pub base_duration: Duration,
    /// Optional upper bound on a single reconnect delay. `None` (the default) preserves the
    /// pre-existing unbounded doubling behavior. Once the multiplier saturates near the bit
    /// width that can still produce very long sleeps, so callers that need the client to
    /// actually reconnect can set `Some(...)` to clamp the delay.
    pub max_delay: Option<Duration>,
}

impl ExponentialBackoff {
    pub const DEFAULT_DURATION: Duration = Duration::from_millis(1000);
}

impl Default for ExponentialBackoff {
    fn default() -> Self {
        Self {
            max_times: None,
            base_duration: Self::DEFAULT_DURATION,
            max_delay: None,
        }
    }
}

impl SseRetryPolicy for ExponentialBackoff {
    fn retry(&self, current_times: usize) -> Option<Duration> {
        if let Some(max_times) = self.max_times
            && current_times >= max_times
        {
            return None;
        }
        // `current_times` is unbounded when `max_times` is unset, so the exponent can reach
        // the bit width. Saturate the multiplier at `u32::MAX` and use saturating multiplication
        // for the base duration so the delay stays monotonic and panic-free instead of an
        // overflow panic (debug) or a wrapped-to-zero backoff (release).
        let multiplier = 2u32.saturating_pow(current_times as u32);
        let delay = self.base_duration.saturating_mul(multiplier);
        Some(match self.max_delay {
            Some(max_delay) => delay.min(max_delay),
            None => delay,
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct NeverRetry;

impl SseRetryPolicy for NeverRetry {
    fn retry(&self, _current_times: usize) -> Option<Duration> {
        None
    }
}

#[derive(Debug, Default)]
pub struct NeverReconnect<E> {
    error: Option<E>,
}

impl<E: std::error::Error + Send> SseStreamReconnect for NeverReconnect<E> {
    type Error = E;
    type Future = futures::future::Ready<Result<BoxedSseResponse, Self::Error>>;
    fn retry_connection(&mut self, _last_event_id: Option<&str>) -> Self::Future {
        futures::future::ready(Err(self.error.take().expect("should not be called again")))
    }
}

/// Controls whether an SSE reconnection failure should follow the retry policy or stop.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ReconnectErrorDisposition {
    Retry,
    Terminate,
}

/// Abstraction for SSE reconnection logic. Implementors can hook into
/// [`handle_control_event`](Self::handle_control_event) to consume control
/// frames (e.g. `event: endpoint`) that arrive when a server restarts an SSE
/// stream. The default implementation is a no-op, keeping existing behaviour
/// intact.
pub(crate) trait SseStreamReconnect {
    type Error: std::error::Error;
    type Future: Future<Output = Result<BoxedSseResponse, Self::Error>> + Send;
    fn retry_connection(&mut self, last_event_id: Option<&str>) -> Self::Future;
    fn classify_reconnect_error(&self, _error: &Self::Error) -> ReconnectErrorDisposition {
        ReconnectErrorDisposition::Retry
    }
    fn handle_control_event(&mut self, _event: &Sse) -> Result<(), Self::Error> {
        Ok(())
    }
    fn handle_stream_error(
        &mut self,
        error: &(dyn std::error::Error + 'static),
        last_event_id: Option<&str>,
    ) {
        if let Some(id) = last_event_id {
            tracing::warn!(%id, "sse stream error: {error}");
        } else {
            tracing::warn!("sse stream error: {error}");
        }
    }
    fn map_fatal_stream_error(&mut self, error: SseError) -> Option<Self::Error> {
        tracing::warn!("fatal sse stream error: {error}");
        None
    }
}

/// How long a reconnected SSE stream must stay open without delivering an event
/// before its reconnect retry counter is reset.
const RETRY_RESET_AFTER: Duration = Duration::from_secs(1);

fn next_retry_after_connected_close(
    retry_policy: &dyn SseRetryPolicy,
    server_retry_interval: Option<Duration>,
    connected_retry_times: &mut usize,
    connected_at: &mut Option<tokio::time::Instant>,
) -> Option<(Duration, usize)> {
    if connected_at
        .take()
        .is_some_and(|at| at.elapsed() >= RETRY_RESET_AFTER)
    {
        *connected_retry_times = 0;
    }
    let retry_times = *connected_retry_times;
    let interval = retry_policy.retry(retry_times).map(|interval| {
        if retry_times == 0 {
            server_retry_interval.unwrap_or(interval)
        } else {
            server_retry_interval
                .map(|server_retry| server_retry.max(interval))
                .unwrap_or(interval)
        }
    })?;
    Some((interval, retry_times))
}

pin_project_lite::pin_project! {
    pub(crate) struct SseAutoReconnectStream<R>
    where R: SseStreamReconnect
     {
        retry_policy: Arc<dyn SseRetryPolicy>,
        reconnect_only_after_event_id: bool,
        last_event_id: Option<String>,
        server_retry_interval: Option<Duration>,
        connected_retry_times: usize,
        connected_at: Option<tokio::time::Instant>,
        connector: R,
        #[pin]
        state: SseAutoReconnectStreamState<R::Future>,
    }
}

impl<R: SseStreamReconnect> SseAutoReconnectStream<R> {
    pub fn new(
        stream: BoxedSseResponse,
        connector: R,
        retry_policy: Arc<dyn SseRetryPolicy>,
    ) -> Self {
        Self {
            retry_policy,
            reconnect_only_after_event_id: false,
            last_event_id: None,
            server_retry_interval: None,
            connected_retry_times: 0,
            connected_at: None,
            connector,
            state: SseAutoReconnectStreamState::Connected { stream },
        }
    }

    pub fn new_after_event_id(
        stream: BoxedSseResponse,
        connector: R,
        retry_policy: Arc<dyn SseRetryPolicy>,
    ) -> Self {
        Self {
            retry_policy,
            reconnect_only_after_event_id: true,
            last_event_id: None,
            server_retry_interval: None,
            connected_retry_times: 0,
            connected_at: None,
            connector,
            state: SseAutoReconnectStreamState::Connected { stream },
        }
    }
}

impl<E: std::error::Error + Send> SseAutoReconnectStream<NeverReconnect<E>> {
    #[allow(dead_code)]
    pub(crate) fn never_reconnect(stream: BoxedSseResponse, error_when_reconnect: E) -> Self {
        Self {
            retry_policy: Arc::new(NeverRetry),
            reconnect_only_after_event_id: false,
            last_event_id: None,
            server_retry_interval: None,
            connected_retry_times: 0,
            connected_at: None,
            connector: NeverReconnect {
                error: Some(error_when_reconnect),
            },
            state: SseAutoReconnectStreamState::Connected { stream },
        }
    }
}

pin_project_lite::pin_project! {
    #[project = SseAutoReconnectStreamStateProj]
    #[non_exhaustive]
    pub enum SseAutoReconnectStreamState<F> {
        Connected {
            #[pin]
            stream: BoxedSseResponse,
        },
        Retrying {
            retry_times: usize,
            #[pin]
            retrying: F,
        },
        WaitingNextRetry {
            #[pin]
            sleep: tokio::time::Sleep,
            retry_times: usize,
        },
        Terminated,
    }
}

impl<R> Stream for SseAutoReconnectStream<R>
where
    R: SseStreamReconnect,
{
    type Item = Result<ServerJsonRpcMessage, R::Error>;
    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        loop {
            let mut this = self.as_mut().project();
            // let this_state = this.state.as_mut().project()
            let state = this.state.as_mut().project();
            let next_state = match state {
                SseAutoReconnectStreamStateProj::Connected { stream } => {
                    match ready!(stream.poll_next(cx)) {
                        Some(Ok(sse)) => {
                            if let Some(new_server_retry) = sse.retry {
                                *this.server_retry_interval =
                                    Some(Duration::from_millis(new_server_retry));
                            }
                            // An empty id resets the cursor. An omitted id leaves it unchanged.
                            if let Some(ref event_id) = sse.id {
                                *this.last_event_id =
                                    (!event_id.is_empty()).then(|| event_id.clone());
                            }
                            // Only treat blank/`message` events as JSON-RPC payloads.
                            // Other control frames (endpoint, ping, etc.) are passed to
                            // the reconnection handler.
                            let is_message_event =
                                matches!(sse.event.as_deref(), None | Some("") | Some("message"));
                            if !is_message_event {
                                match this.connector.handle_control_event(&sse) {
                                    Ok(()) => {
                                        *this.connected_retry_times = 0;
                                        *this.connected_at = None;
                                        continue;
                                    }
                                    Err(e) => {
                                        this.state.set(SseAutoReconnectStreamState::Terminated);
                                        return Poll::Ready(Some(Err(e)));
                                    }
                                }
                            }
                            match sse.data.as_deref() {
                                None | Some("") => {
                                    // SEP-1699 priming events carry a non-empty event ID with
                                    // empty data and may close immediately on polling servers;
                                    // reset the counter so `max_times` does not cut off valid
                                    // long-running polls, while leaving id-less empty frames
                                    // counted.
                                    if sse.id.as_deref().is_some_and(|id| !id.is_empty()) {
                                        *this.connected_retry_times = 0;
                                        *this.connected_at = None;
                                    }
                                    continue;
                                }
                                Some(data) => {
                                    match serde_json::from_str::<ServerJsonRpcMessage>(data) {
                                        Err(e) => {
                                            // Downgrade to debug to avoid noisy logs when servers emit
                                            // non-JSON payloads as message frames. Include last_event_id
                                            // to aid troubleshooting while keeping default behaviour.
                                            let last_id =
                                                this.last_event_id.as_deref().unwrap_or("");
                                            tracing::debug!(last_event_id=%last_id, "failed to deserialize server message: {e}");
                                            continue;
                                        }
                                        Ok(message) => {
                                            *this.connected_retry_times = 0;
                                            *this.connected_at = None;
                                            return Poll::Ready(Some(Ok(message)));
                                        }
                                    }
                                }
                            }
                        }
                        Some(Err(e)) => {
                            if is_event_too_large_error(&e) {
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(
                                    this.connector.map_fatal_stream_error(e).map(Err),
                                );
                            }
                            if *this.reconnect_only_after_event_id && this.last_event_id.is_none() {
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(
                                    this.connector.map_fatal_stream_error(e).map(Err),
                                );
                            }
                            this.connector
                                .handle_stream_error(&e, this.last_event_id.as_deref());
                            if let Some((interval, retry_times)) = next_retry_after_connected_close(
                                this.retry_policy.as_ref(),
                                *this.server_retry_interval,
                                this.connected_retry_times,
                                this.connected_at,
                            ) {
                                tracing::debug!(
                                    ?interval,
                                    retry_times,
                                    "sse stream errored, waiting before reconnecting"
                                );
                                SseAutoReconnectStreamState::WaitingNextRetry {
                                    sleep: tokio::time::sleep(interval),
                                    retry_times,
                                }
                            } else {
                                tracing::debug!("sse stream errored, no reconnect policy");
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(
                                    this.connector.map_fatal_stream_error(e).map(Err),
                                );
                            }
                        }
                        None => {
                            if *this.reconnect_only_after_event_id && this.last_event_id.is_none() {
                                tracing::debug!(
                                    "sse response ended before an event ID was received; cannot resume"
                                );
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(None);
                            }
                            // Per SEP-1699, a graceful stream close is
                            // reconnectable.  If the server sent a `retry` field
                            // we MUST wait that long before reconnecting.
                            if let Some((interval, retry_times)) = next_retry_after_connected_close(
                                this.retry_policy.as_ref(),
                                *this.server_retry_interval,
                                this.connected_retry_times,
                                this.connected_at,
                            ) {
                                tracing::debug!(
                                    ?interval,
                                    retry_times,
                                    "sse stream ended gracefully, reconnecting"
                                );
                                SseAutoReconnectStreamState::WaitingNextRetry {
                                    sleep: tokio::time::sleep(interval),
                                    retry_times,
                                }
                            } else {
                                tracing::debug!("sse stream terminated, no reconnect policy");
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(None);
                            }
                        }
                    }
                }
                SseAutoReconnectStreamStateProj::Retrying {
                    retry_times,
                    retrying,
                } => {
                    let retry_result = ready!(retrying.poll(cx));
                    match retry_result {
                        Ok(new_stream) => {
                            *this.connected_retry_times = *retry_times + 1;
                            *this.connected_at = Some(tokio::time::Instant::now());
                            SseAutoReconnectStreamState::Connected { stream: new_stream }
                        }
                        Err(e) => {
                            tracing::debug!("retry sse stream error: {e}");
                            if let ReconnectErrorDisposition::Terminate =
                                this.connector.classify_reconnect_error(&e)
                            {
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(Some(Err(e)));
                            }
                            *retry_times += 1;
                            if let Some(interval) = this.retry_policy.retry(*retry_times) {
                                let interval = this
                                    .server_retry_interval
                                    .map(|server_retry_interval| {
                                        server_retry_interval.max(interval)
                                    })
                                    .unwrap_or(interval);
                                let sleep = tokio::time::sleep(interval);
                                SseAutoReconnectStreamState::WaitingNextRetry {
                                    sleep,
                                    retry_times: *retry_times,
                                }
                            } else {
                                tracing::error!("sse stream error: {e}, max retry times reached");
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(Some(Err(e)));
                            }
                        }
                    }
                }
                SseAutoReconnectStreamStateProj::WaitingNextRetry { sleep, retry_times } => {
                    ready!(sleep.poll(cx));
                    let retrying = this
                        .connector
                        .retry_connection(this.last_event_id.as_deref());
                    let retry_times = *retry_times;
                    SseAutoReconnectStreamState::Retrying {
                        retry_times,
                        retrying,
                    }
                }
                SseAutoReconnectStreamStateProj::Terminated => {
                    return Poll::Ready(None);
                }
            };
            // update the state
            this.state.set(next_state);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Debug, Error)]
    enum TestReconnectError {
        #[error("SSE stream error: {0}")]
        Sse(SseError),
        #[error("unexpected reconnect")]
        Reconnect,
    }

    struct CountingReconnect {
        attempts: Arc<AtomicUsize>,
    }

    impl SseStreamReconnect for CountingReconnect {
        type Error = TestReconnectError;
        type Future = futures::future::Ready<Result<BoxedSseResponse, Self::Error>>;

        fn retry_connection(&mut self, _last_event_id: Option<&str>) -> Self::Future {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            futures::future::ready(Err(TestReconnectError::Reconnect))
        }

        fn map_fatal_stream_error(&mut self, error: SseError) -> Option<Self::Error> {
            Some(TestReconnectError::Sse(error))
        }
    }

    #[rstest::rstest]
    #[case::unknown("foo: bar", Sse::default())]
    #[case::bare_unknown("foo", Sse::default())]
    #[case::case_sensitive("Data: ignored", Sse::default())]
    #[case::event("event: ping\nevent: message", Sse::default().event("message"))]
    #[case::id("id: old\nid: new", Sse::default().id("new"))]
    #[case::retry("retry: 1\nretry:000", Sse::default().retry(0))]
    #[case::empty_retry("retry:", Sse::default())]
    #[case::invalid_retry("retry: abc", Sse::default())]
    #[case::bare_event("event: ping\nevent", Sse::default().event(""))]
    #[case::bare_id("id: old\nid", Sse::default().id(""))]
    #[case::nul_id("id: good\nid: bad\0id", Sse::default().id("good"))]
    #[case::invalid_after_valid(
        "retry: 37\nretry\nretry:\nretry: -1\nretry: +1\nretry: 10ms\nretry: 1 2\n\
         retry:  3\nretry: 4 \nretry: ５\nretry: 18446744073709551616",
        Sse::default().retry(37)
    )]
    #[tokio::test]
    async fn whatwg_fields_preserve_the_message(#[case] fields: &str, #[case] expected: Sse) {
        let body = Bytes::from(format!("{fields}\ndata: ok\n\n"));
        let source = futures::stream::iter([Ok::<_, std::io::Error>(body)]);
        let mut stream = bounded_sse_stream(source, 1024);

        assert_eq!(stream.next().await.unwrap().unwrap(), expected.data("ok"));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn whatwg_lines_are_independent_of_chunk_boundaries() {
        let body = Bytes::from_static(
            "\u{feff}data:  한:글\r\n: comment\rdata\rdata:\tend\n\
             event: ping\nevent: message\rid:1\nretry:10\r\r\
             \u{feff}data: ignored\n\ndata\n\ndata: unfinished\n"
                .as_bytes(),
        );
        for split in 0..=body.len() {
            let source = futures::stream::iter([
                Ok::<_, std::io::Error>(body.slice(..split)),
                Ok(body.slice(split..)),
            ]);
            let mut stream = bounded_sse_stream(source, 1024);

            assert_eq!(
                stream.next().await.unwrap().unwrap(),
                Sse::default()
                    .data(" 한:글\n\n\tend")
                    .event("message")
                    .id("1")
                    .retry(10),
                "split at byte {split}"
            );
            assert_eq!(
                stream.next().await.unwrap().unwrap(),
                Sse::default().data("")
            );
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn whatwg_replaces_invalid_utf8_in_field_values() {
        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: a\xffb\nid: \xfe\n\n",
        ))]);
        let mut stream = bounded_sse_stream(source, 1024);

        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Sse::default().data("a\u{fffd}b").id("\u{fffd}")
        );
    }

    #[tokio::test]
    async fn whatwg_ignored_lines_still_count_toward_the_raw_event_limit() {
        let source = futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"foo: abc\n")),
            Ok(Bytes::from_static(b"retry: bad\n\n")),
            Ok(Bytes::from_static(b"data: ok\n\n")),
        ]);
        let mut stream = bounded_sse_stream(source, 16);

        let error = stream.next().await.unwrap().unwrap_err();
        assert!(is_event_too_large_error(&error));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn whatwg_unknown_field_before_first_id_does_not_close_the_response() {
        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
            b"foo: bar\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[]}}\n\n",
        ))]);
        let attempts = Arc::new(AtomicUsize::new(0));
        let stream = SseAutoReconnectStream::new_after_event_id(
            bounded_sse_stream(source, 1024),
            CountingReconnect {
                attempts: attempts.clone(),
            },
            Arc::new(NeverRetry),
        );
        let mut stream = std::pin::pin!(stream);

        assert!(matches!(
            stream.next().await,
            Some(Ok(ServerJsonRpcMessage::Response(_)))
        ));
        assert!(stream.next().await.is_none());
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn bounded_sse_stream_rejects_unterminated_event_over_limit() {
        let source = futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"data: aaaaa")),
            Ok(Bytes::from_static(b"aaaaaa")),
        ]);
        let mut stream = bounded_sse_stream(source, 16);

        let error = stream.next().await.unwrap().unwrap_err();

        assert!(
            error.to_string().contains("maximum size of 16 bytes"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn bounded_sse_stream_resets_limit_after_event_terminator() {
        let source = futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"data: a\r")),
            Ok(Bytes::from_static(b"\n\r\ndata: b\n\n")),
        ]);
        let mut stream = bounded_sse_stream(source, 8);

        let first = stream.next().await.unwrap().unwrap();
        let second = stream.next().await.unwrap().unwrap();

        assert_eq!(
            (first.data.as_deref(), second.data.as_deref()),
            (Some("a"), Some("b"))
        );
    }

    #[tokio::test]
    async fn bounded_sse_stream_passes_event_at_exact_limit() {
        let source =
            futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"data: ab\n\n"))]);
        let mut stream = bounded_sse_stream(source, 9);

        let event = stream.next().await.unwrap().unwrap();
        assert_eq!(event.data.as_deref(), Some("ab"));
    }

    #[tokio::test]
    async fn bounded_sse_stream_rejects_oversize_split_across_many_chunks() {
        let source = futures::stream::iter(
            std::iter::repeat_with(|| Ok::<_, std::io::Error>(Bytes::from_static(b"data: x")))
                .take(20),
        );
        let mut stream = bounded_sse_stream(source, 32);

        let mut found_error = false;
        while let Some(item) = stream.next().await {
            if item.is_err() {
                found_error = true;
                break;
            }
        }
        assert!(found_error, "expected oversize error");
    }

    #[tokio::test]
    async fn bounded_sse_stream_handles_crlf_split_across_chunks() {
        let source = futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"data: hello\r")),
            Ok(Bytes::from_static(b"\n\ndata: world\n\n")),
        ]);
        let mut stream = bounded_sse_stream(source, 64);

        let first = stream.next().await.unwrap().unwrap();
        let second = stream.next().await.unwrap().unwrap();

        assert_eq!(first.data.as_deref(), Some("hello"));
        assert_eq!(second.data.as_deref(), Some("world"));
    }

    #[tokio::test]
    async fn bounded_sse_stream_discards_completed_comment_lines_from_limit() {
        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
            b": ping\n: ping\n: ping\n",
        ))]);
        let mut stream = bounded_sse_stream(source, 6);

        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn bounded_sse_stream_comments_do_not_reset_accumulated_data() {
        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: a\n: ping\ndata: b\n",
        ))]);
        let mut stream = bounded_sse_stream(source, 14);

        assert!(stream.next().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn bounded_sse_stream_counts_multiline_data_join_newlines() {
        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: aaa\ndata: bbb\n\n",
        ))]);
        let mut stream = bounded_sse_stream(source, 18);

        let error = stream.next().await.unwrap().unwrap_err();
        assert!(
            error.to_string().contains("maximum size"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn bounded_sse_stream_propagates_source_error() {
        let source = futures::stream::iter([Err::<Bytes, _>(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ))]);
        let mut stream = bounded_sse_stream(source, 1024);

        let error = stream.next().await.unwrap().unwrap_err();
        assert!(
            error.to_string().contains("connection reset"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn is_event_too_large_error_detects_oversize() {
        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from(vec![b'A'; 100]))]);
        let mut stream = bounded_sse_stream(source, 8);

        let error = stream.next().await.unwrap().unwrap_err();
        assert!(is_event_too_large_error(&error));
    }

    #[tokio::test]
    async fn is_event_too_large_error_rejects_other_errors() {
        let source =
            futures::stream::iter([Err::<Bytes, _>(std::io::Error::other("something else"))]);
        let mut stream = bounded_sse_stream(source, 1024);

        let error = stream.next().await.unwrap().unwrap_err();
        assert!(!is_event_too_large_error(&error));
    }

    #[tokio::test]
    async fn oversized_event_returns_error_without_reconnecting() {
        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from(vec![b'A'; 100]))]);
        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = CountingReconnect {
            attempts: attempts.clone(),
        };
        let stream = SseAutoReconnectStream::new(
            bounded_sse_stream(source, 8),
            connector,
            Arc::new(FixedInterval {
                max_times: Some(1),
                duration: Duration::ZERO,
            }),
        );
        let mut stream = std::pin::pin!(stream);

        let result = stream.next().await;

        assert!(
            matches!(result, Some(Err(TestReconnectError::Sse(_))))
                && attempts.load(Ordering::Relaxed) == 0
        );
    }

    #[tokio::test]
    async fn skipped_events_do_not_grow_the_stack() {
        // Every frame here fails to deserialize, so each one takes the "skip this
        // event" path. The inner stream is always ready, so nothing yields in
        // between: when that path recursed into poll_next instead of looping, this
        // overflowed the stack and aborted the process.
        const SKIPPED_EVENTS: usize = 50_000;
        let mut payload = Vec::with_capacity(SKIPPED_EVENTS * 9);
        for _ in 0..SKIPPED_EVENTS {
            payload.extend_from_slice(b"data: x\n\n");
        }

        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from(payload))]);
        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = CountingReconnect {
            attempts: attempts.clone(),
        };
        let stream = SseAutoReconnectStream::new(
            bounded_sse_stream(source, 1024),
            connector,
            Arc::new(NeverRetry),
        );
        let mut stream = std::pin::pin!(stream);

        assert!(stream.next().await.is_none());
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
    }

    #[rstest::rstest]
    #[case::missing(b"")]
    #[case::empty(b"id:\ndata:\n\n")]
    #[case::reset(b"id: 17\ndata:\n\nid:\ndata:\n\n")]
    #[case::bare_reset(b"id: 17\ndata:\n\nid\ndata:\n\n")]
    #[tokio::test]
    async fn response_without_event_id_does_not_reconnect(#[case] body: &'static [u8]) {
        let source = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(body))]);
        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = CountingReconnect {
            attempts: attempts.clone(),
        };
        let stream = SseAutoReconnectStream::new_after_event_id(
            bounded_sse_stream(source, 1024),
            connector,
            Arc::new(FixedInterval {
                max_times: Some(1),
                duration: Duration::ZERO,
            }),
        );
        let mut stream = std::pin::pin!(stream);

        assert!(stream.next().await.is_none());
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
    }

    /// Reconnects with a stream that sends one notification with an ID but no
    /// `retry` field, then closes, recording when each reconnect happens.
    struct ClosingReconnect {
        reconnects: Arc<std::sync::Mutex<Vec<tokio::time::Instant>>>,
    }

    impl SseStreamReconnect for ClosingReconnect {
        type Error = TestReconnectError;
        type Future = futures::future::Ready<Result<BoxedSseResponse, Self::Error>>;

        fn retry_connection(&mut self, _last_event_id: Option<&str>) -> Self::Future {
            let mut reconnects = self.reconnects.lock().unwrap();
            reconnects.push(tokio::time::Instant::now());
            let mut sse = Sse::default()
                .data(r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#);
            sse.id = Some(format!("{}", reconnects.len() + 1));
            futures::future::ready(Ok(futures::stream::iter([Ok(sse)]).boxed()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn server_retry_interval_applies_to_every_graceful_reconnect() {
        let mut first = Sse::default().data("");
        first.id = Some("1".into());
        first.retry = Some(5000);
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new(
            futures::stream::iter([Ok(first)]).boxed(),
            ClosingReconnect {
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff::default()),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        for _ in 0..3 {
            assert!(matches!(stream.next().await, Some(Ok(_))));
        }

        let reconnects = reconnects.lock().unwrap();
        let offsets: Vec<_> = reconnects.iter().map(|at| *at - start).collect();
        assert_eq!(
            offsets,
            [5, 10, 15].map(Duration::from_secs),
            "the server's retry interval should be used for every reconnect, not just the first"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn never_retry_does_not_reconnect_after_graceful_close_with_server_retry() {
        let mut first = Sse::default().data("");
        first.id = Some("1".into());
        first.retry = Some(5000);
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new(
            futures::stream::iter([Ok(first)]).boxed(),
            ClosingReconnect {
                reconnects: reconnects.clone(),
            },
            Arc::new(NeverRetry),
        );
        let mut stream = std::pin::pin!(stream);

        assert!(stream.next().await.is_none());
        assert!(reconnects.lock().unwrap().is_empty());
    }

    #[test]
    fn exponential_backoff_saturates_at_high_retry_counts() {
        // With `max_times` unset, `current_times` can reach the bit width. The old
        // `2u32.pow(current_times)` panicked in debug builds and wrapped in release;
        // the saturating implementation must return a monotonic, non-zero delay instead.
        let policy = ExponentialBackoff {
            max_times: None,
            base_duration: Duration::from_millis(1),
            max_delay: None,
        };
        let mut previous = Duration::ZERO;
        for current_times in [31usize, 32, 63, 64, 100] {
            let delay = policy
                .retry(current_times)
                .expect("unbounded policy never gives up");
            assert!(
                !delay.is_zero(),
                "delay must stay non-zero at {current_times}"
            );
            assert!(
                delay >= previous,
                "delay must stay monotonic at {current_times}"
            );
            previous = delay;
        }
    }

    #[test]
    fn exponential_backoff_caps_delay_at_max_delay() {
        // An explicit cap keeps the unbounded doubling policy from producing decades-long
        // sleeps once the multiplier saturates. The delay must grow monotonically, stop at
        // the configured ceiling, and never exceed it.
        let policy = ExponentialBackoff {
            max_times: None,
            base_duration: Duration::from_secs(1),
            max_delay: Some(Duration::from_secs(30)),
        };
        let mut previous = Duration::ZERO;
        for current_times in [0usize, 1, 2, 3, 4, 5, 10, 32, 64, 100] {
            let delay = policy
                .retry(current_times)
                .expect("unbounded policy never gives up");
            assert!(
                delay >= previous,
                "delay must stay monotonic at {current_times}"
            );
            assert!(
                delay <= Duration::from_secs(30),
                "delay must respect max_delay at {current_times}"
            );
            previous = delay;
        }
        // Beyond the ceiling the delay stays pinned at max_delay.
        assert_eq!(
            policy.retry(100).expect("never gives up"),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn exponential_backoff_respects_max_times() {
        let policy = ExponentialBackoff {
            max_times: Some(3),
            base_duration: Duration::from_millis(1),
            max_delay: None,
        };
        assert!(policy.retry(0).is_some());
        assert!(policy.retry(2).is_some());
        assert!(policy.retry(3).is_none());
    }

    #[tokio::test]
    async fn never_retry_does_not_reconnect_after_stream_error() {
        let source = futures::stream::iter([Err::<Bytes, _>(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ))]);
        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = CountingReconnect {
            attempts: attempts.clone(),
        };
        let stream = SseAutoReconnectStream::new(
            bounded_sse_stream(source, 1024),
            connector,
            Arc::new(NeverRetry),
        );
        let mut stream = std::pin::pin!(stream);

        let result = stream.next().await;

        assert!(matches!(result, Some(Err(TestReconnectError::Sse(_)))));
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn max_times_zero_does_not_reconnect_after_stream_error() {
        let source = futures::stream::iter([Err::<Bytes, _>(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ))]);
        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = CountingReconnect {
            attempts: attempts.clone(),
        };
        let stream = SseAutoReconnectStream::new(
            bounded_sse_stream(source, 1024),
            connector,
            Arc::new(FixedInterval {
                max_times: Some(0),
                duration: Duration::ZERO,
            }),
        );
        let mut stream = std::pin::pin!(stream);

        let result = stream.next().await;

        assert!(matches!(result, Some(Err(TestReconnectError::Sse(_)))));
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn server_retry_interval_applies_after_stream_error() {
        let source = futures::stream::iter([
            Ok::<Bytes, std::io::Error>(Bytes::from_static(b"id: 1\nretry: 5000\ndata: \n\n")),
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "connection reset",
            )),
        ]);
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new(
            bounded_sse_stream(source, 1024),
            ClosingReconnect {
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff::default()),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        assert!(matches!(stream.next().await, Some(Ok(_))));

        let reconnects = reconnects.lock().unwrap();
        let offsets: Vec<_> = reconnects.iter().map(|at| *at - start).collect();
        assert_eq!(
            offsets,
            [Duration::from_secs(5)],
            "the server's retry interval should be respected after a stream error"
        );
    }

    #[tokio::test]
    async fn graceful_close_with_never_retry_transitions_to_terminated() {
        let polls = Arc::new(AtomicUsize::new(0));
        let polls_clone = polls.clone();
        // A non-fused inner stream that returns `None` on the first poll and
        // yields a valid JSON-RPC notification if polled again. Without
        // transitioning to `Terminated`, a second `poll_next` polls the inner
        // stream again and surfaces `Some(Ok(_))`.
        let inner: BoxedSseResponse = futures::stream::poll_fn(move |_cx| {
            if polls_clone.fetch_add(1, Ordering::Relaxed) == 0 {
                Poll::Ready(None)
            } else {
                let sse = Sse::default()
                    .data(r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#);
                Poll::Ready(Some(Ok(sse)))
            }
        })
        .boxed();

        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = CountingReconnect {
            attempts: attempts.clone(),
        };
        let stream = SseAutoReconnectStream::new(inner, connector, Arc::new(NeverRetry));
        let mut stream = std::pin::pin!(stream);

        assert!(stream.next().await.is_none());
        assert!(stream.next().await.is_none());
        assert_eq!(polls.load(Ordering::Relaxed), 1);
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
    }

    enum ScriptedReconnectReply {
        Empty,
        PrimingEvent,
        IdlessEmptyFrame,
        MalformedFrame,
        Notification,
        QuietThenClose(Duration),
        ImmediateStreamError,
    }

    struct ScriptedReconnect {
        replies: std::collections::VecDeque<ScriptedReconnectReply>,
        reconnects: Arc<std::sync::Mutex<Vec<tokio::time::Instant>>>,
    }

    impl SseStreamReconnect for ScriptedReconnect {
        type Error = TestReconnectError;
        type Future = futures::future::Ready<Result<BoxedSseResponse, Self::Error>>;

        fn retry_connection(&mut self, _last_event_id: Option<&str>) -> Self::Future {
            let mut reconnects = self.reconnects.lock().unwrap();
            reconnects.push(tokio::time::Instant::now());
            let idx = reconnects.len();
            drop(reconnects);

            let reply = self
                .replies
                .pop_front()
                .unwrap_or(ScriptedReconnectReply::Empty);
            let stream: BoxedSseResponse = match reply {
                ScriptedReconnectReply::Empty => futures::stream::empty().boxed(),
                ScriptedReconnectReply::PrimingEvent => {
                    let mut sse = Sse::default().data("");
                    sse.id = Some(format!("prime-{idx}"));
                    futures::stream::iter([Ok(sse)]).boxed()
                }
                ScriptedReconnectReply::IdlessEmptyFrame => {
                    let sse = Sse::default().data("");
                    futures::stream::iter([Ok(sse)]).boxed()
                }
                ScriptedReconnectReply::MalformedFrame => {
                    let mut sse = Sse::default().data("not-json");
                    sse.id = Some(format!("bad-{idx}"));
                    futures::stream::iter([Ok(sse)]).boxed()
                }
                ScriptedReconnectReply::Notification => {
                    let mut sse = Sse::default()
                        .data(r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#);
                    sse.id = Some(format!("msg-{idx}"));
                    futures::stream::iter([Ok(sse)]).boxed()
                }
                ScriptedReconnectReply::QuietThenClose(stay_open) => {
                    futures::stream::once(async move {
                        tokio::time::sleep(stay_open).await;
                    })
                    .filter_map(|_| futures::future::ready(None))
                    .boxed()
                }
                ScriptedReconnectReply::ImmediateStreamError => {
                    let source = futures::stream::iter([Err::<Bytes, _>(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "connection reset",
                    ))]);
                    bounded_sse_stream(source, 1024)
                }
            };
            futures::future::ready(Ok(stream))
        }

        fn map_fatal_stream_error(&mut self, error: SseError) -> Option<Self::Error> {
            Some(TestReconnectError::Sse(error))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn empty_reconnects_respect_max_times_and_exponential_backoff() {
        let mut initial = Sse::default().data("");
        initial.id = Some("1".into());
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new_after_event_id(
            futures::stream::iter([Ok(initial)]).boxed(),
            ScriptedReconnect {
                replies: std::collections::VecDeque::new(),
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff {
                max_times: Some(3),
                base_duration: Duration::from_millis(100),
                max_delay: None,
            }),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        assert!(stream.next().await.is_none());
        assert!(stream.next().await.is_none());

        let offsets: Vec<_> = reconnects
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect();
        assert_eq!(
            offsets,
            [100, 300, 700].map(Duration::from_millis),
            "empty 200 reconnects should back off exponentially and stop after max_times"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn empty_reconnects_respect_max_times_with_zero_delay_policy() {
        let mut initial = Sse::default().data("");
        initial.id = Some("1".into());
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new_after_event_id(
            futures::stream::iter([Ok(initial)]).boxed(),
            ScriptedReconnect {
                replies: std::collections::VecDeque::new(),
                reconnects: reconnects.clone(),
            },
            Arc::new(FixedInterval {
                max_times: Some(3),
                duration: Duration::ZERO,
            }),
        );
        let mut stream = std::pin::pin!(stream);

        assert!(stream.next().await.is_none());
        assert_eq!(reconnects.lock().unwrap().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_delivering_event_resets_retry_count() {
        let mut initial = Sse::default().data("");
        initial.id = Some("1".into());
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new_after_event_id(
            futures::stream::iter([Ok(initial)]).boxed(),
            ScriptedReconnect {
                replies: std::collections::VecDeque::from([
                    ScriptedReconnectReply::Empty,
                    ScriptedReconnectReply::Notification,
                    ScriptedReconnectReply::Empty,
                    ScriptedReconnectReply::Empty,
                ]),
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff {
                max_times: Some(2),
                base_duration: Duration::from_millis(100),
                max_delay: None,
            }),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        assert!(matches!(stream.next().await, Some(Ok(_))));
        assert!(stream.next().await.is_none());

        let offsets: Vec<_> = reconnects
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect();
        assert_eq!(
            offsets,
            [100, 300, 400, 600].map(Duration::from_millis),
            "delivering an event should reset both retry_times and backoff"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn priming_event_resets_retry_count_on_polling_server() {
        let mut initial = Sse::default().data("");
        initial.id = Some("1".into());
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new_after_event_id(
            futures::stream::iter([Ok(initial)]).boxed(),
            ScriptedReconnect {
                replies: std::collections::VecDeque::from([
                    ScriptedReconnectReply::PrimingEvent,
                    ScriptedReconnectReply::PrimingEvent,
                    ScriptedReconnectReply::PrimingEvent,
                    ScriptedReconnectReply::Notification,
                ]),
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff {
                max_times: Some(2),
                base_duration: Duration::from_millis(100),
                max_delay: None,
            }),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        assert!(matches!(stream.next().await, Some(Ok(_))));

        let offsets: Vec<_> = reconnects
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect();
        assert_eq!(
            offsets,
            [100, 200, 300, 400].map(Duration::from_millis),
            "SEP-1699 priming events should reset the retry counter"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_stream_staying_open_past_grace_period_resets_retry_count() {
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new(
            futures::stream::empty().boxed(),
            ScriptedReconnect {
                replies: std::collections::VecDeque::from([
                    ScriptedReconnectReply::Empty,
                    ScriptedReconnectReply::QuietThenClose(Duration::from_secs(2)),
                    ScriptedReconnectReply::Notification,
                ]),
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff {
                max_times: Some(2),
                base_duration: Duration::from_millis(100),
                max_delay: None,
            }),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        assert!(matches!(stream.next().await, Some(Ok(_))));

        let offsets: Vec<_> = reconnects
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect();
        assert_eq!(
            offsets,
            [100, 300, 2400].map(Duration::from_millis),
            "a quiet stream that stays open past RETRY_RESET_AFTER should reset retry_times"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn empty_reconnect_after_server_retry_interval_still_backs_off() {
        let mut initial = Sse::default().data("");
        initial.id = Some("1".into());
        initial.retry = Some(50);
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new_after_event_id(
            futures::stream::iter([Ok(initial)]).boxed(),
            ScriptedReconnect {
                replies: std::collections::VecDeque::new(),
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff {
                max_times: Some(3),
                base_duration: Duration::from_millis(100),
                max_delay: None,
            }),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        assert!(stream.next().await.is_none());

        let offsets: Vec<_> = reconnects
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect();
        assert_eq!(
            offsets,
            [50, 250, 650].map(Duration::from_millis),
            "first reconnect honors server retry interval; subsequent empty reconnects back off"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn reconnected_stream_immediate_error_counts_against_max_times() {
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new(
            futures::stream::empty().boxed(),
            ScriptedReconnect {
                replies: std::collections::VecDeque::from([
                    ScriptedReconnectReply::ImmediateStreamError,
                    ScriptedReconnectReply::ImmediateStreamError,
                ]),
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff {
                max_times: Some(2),
                base_duration: Duration::from_millis(100),
                max_delay: None,
            }),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        assert!(matches!(
            stream.next().await,
            Some(Err(TestReconnectError::Sse(_)))
        ));
        assert!(stream.next().await.is_none());

        let offsets: Vec<_> = reconnects
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect();
        assert_eq!(offsets, [100, 300].map(Duration::from_millis));
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_and_idless_empty_frames_do_not_reset_retry_count() {
        let mut initial = Sse::default().data("");
        initial.id = Some("1".into());
        let reconnects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stream = SseAutoReconnectStream::new_after_event_id(
            futures::stream::iter([Ok(initial)]).boxed(),
            ScriptedReconnect {
                replies: std::collections::VecDeque::from([
                    ScriptedReconnectReply::MalformedFrame,
                    ScriptedReconnectReply::IdlessEmptyFrame,
                    ScriptedReconnectReply::MalformedFrame,
                ]),
                reconnects: reconnects.clone(),
            },
            Arc::new(ExponentialBackoff {
                max_times: Some(3),
                base_duration: Duration::from_millis(100),
                max_delay: None,
            }),
        );
        let mut stream = std::pin::pin!(stream);
        let start = tokio::time::Instant::now();

        assert!(stream.next().await.is_none());

        let offsets: Vec<_> = reconnects
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect();
        assert_eq!(
            offsets,
            [100, 300, 700].map(Duration::from_millis),
            "malformed non-JSON frames and id-less empty frames must not reset retry_times"
        );
    }
}
