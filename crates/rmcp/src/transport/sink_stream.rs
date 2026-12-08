use std::sync::Arc;

use futures::{Sink, Stream};
use tokio::sync::Mutex;

use super::{IntoTransport, Transport};
use crate::service::{RxJsonRpcMessage, ServiceRole, TxJsonRpcMessage};

/// A transport over a [`Sink`] for outgoing and a [`Stream`] for incoming messages.
///
/// After `send` returns an error, or after the flush in `close` fails, the sink may be permanently
/// unusable: the transport must not be used again except for `close`, which then does not poll the
/// sink. `send` itself is not guarded: a `send` after a failed one reaches the sink again, and a
/// sink may panic when polled after a failure.
pub struct SinkStreamTransport<Si, St> {
    stream: St,
    sink: Arc<Mutex<SinkState<Si>>>,
}

struct SinkState<Si> {
    sink: Si,
    /// Set when a `send` or the close flush returned an error, and never cleared: the sink may
    /// then be permanently unusable, and `close` does not poll it again. Only `close` consults
    /// this: a later `send` still reaches the sink (see the type docs).
    failed: bool,
}

impl<Si, St> SinkStreamTransport<Si, St> {
    pub fn new(sink: Si, stream: St) -> Self {
        Self {
            stream,
            sink: Arc::new(Mutex::new(SinkState {
                sink,
                failed: false,
            })),
        }
    }
}

impl<Role: ServiceRole, Si, St> Transport<Role> for SinkStreamTransport<Si, St>
where
    St: Send + Stream<Item = RxJsonRpcMessage<Role>> + Unpin,
    Si: Send + Sink<TxJsonRpcMessage<Role>> + Unpin + 'static,
    Si::Error: std::error::Error + Send + Sync + 'static,
{
    type Error = Si::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<Role>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        use futures::SinkExt;
        let lock = self.sink.clone();
        async move {
            let mut write = lock.lock().await;
            let result = write.sink.send(item).await;
            // A send future dropped while pending leaves `failed` unchanged, so without an
            // earlier failure `close` still flushes what it left buffered.
            if result.is_err() {
                write.failed = true;
            }
            result
        }
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<Role>>> {
        use futures::StreamExt;
        self.stream.next()
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        // `send` is `SinkExt::send`, which leaves its message buffered in the sink if its future
        // is dropped before the flush completes (the service loop abandons the progress write of
        // a request the peer cancelled). Flush it before closing, so that the peer does not get a
        // truncated or missing message. Best effort: once the lock is held, the flush is bounded
        // by CLOSE_FLUSH_TIMEOUT, as in `AsyncRwTransport::close` (a send future that is still
        // alive holds the lock until it ends or is dropped). After a send or an earlier close flush
        // that returned an error, `close` does not poll the sink: it may be permanently unusable,
        // and a sink may panic when polled after a failure. A flush that timed out has not failed
        // (it is still pending), so a later `close` flushes again, bounded again. The sink itself
        // is not closed, as before.
        let mut write = self.sink.lock().await;
        if !write.failed
            && super::flush_before_close::<TxJsonRpcMessage<Role>, _>(&mut write.sink).await
                == super::CloseFlush::Failed
        {
            write.failed = true;
        }
        Ok(())
    }
}

#[non_exhaustive]
pub enum TransportAdapterSinkStream {}

impl<Role, Si, St> IntoTransport<Role, Si::Error, TransportAdapterSinkStream> for (Si, St)
where
    Role: ServiceRole,
    Si: Send + Sink<TxJsonRpcMessage<Role>> + Unpin + 'static,
    St: Send + Stream<Item = RxJsonRpcMessage<Role>> + Unpin + 'static,
    Si::Error: std::error::Error + Send + Sync + 'static,
{
    fn into_transport(self) -> impl Transport<Role, Error = Si::Error> + 'static {
        SinkStreamTransport::new(self.0, self.1)
    }
}

#[non_exhaustive]
pub enum TransportAdapterAsyncCombinedRW {}
impl<Role, S> IntoTransport<Role, S::Error, TransportAdapterAsyncCombinedRW> for S
where
    Role: ServiceRole,
    S: Sink<TxJsonRpcMessage<Role>> + Stream<Item = RxJsonRpcMessage<Role>> + Send + 'static,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    fn into_transport(self) -> impl Transport<Role, Error = S::Error> + 'static {
        use futures::StreamExt;
        IntoTransport::<Role, S::Error, TransportAdapterSinkStream>::into_transport(self.split())
    }
}
