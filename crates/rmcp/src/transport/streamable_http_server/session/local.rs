use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::ParseIntError,
    sync::Arc,
    time::Duration,
};

use futures::{Stream, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use thiserror::Error;
use tokio::{
    sync::{
        mpsc::{Receiver, Sender},
        oneshot,
    },
    time::Instant,
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::instrument;

use crate::{
    RoleServer,
    model::{
        CancelledNotificationParam, ClientJsonRpcMessage, ClientNotification, ClientRequest,
        JsonRpcNotification, JsonRpcRequest, Notification, ProgressNotificationParam,
        ProgressToken, RequestId, ServerJsonRpcMessage, ServerNotification,
    },
    transport::{
        WorkerTransport,
        common::server_side_http::{SessionId, session_id},
        worker::{Worker, WorkerContext, WorkerQuitReason, WorkerSendRequest},
    },
};

#[derive(Debug, Default)]
#[non_exhaustive]
pub struct LocalSessionManager {
    pub sessions: tokio::sync::RwLock<HashMap<SessionId, LocalSessionHandle>>,
    pub session_config: SessionConfig,
    event_store: Option<Arc<dyn EventStore>>,
}

impl LocalSessionManager {
    /// Configure this session manager to use a shared event store.
    pub fn with_event_store(mut self, event_store: Arc<dyn EventStore>) -> Self {
        self.event_store = Some(event_store);
        self
    }

    /// Clone the session handle out of the map, so the lock is released
    /// before the caller waits on the session worker.
    async fn session_handle(
        &self,
        id: &SessionId,
    ) -> Result<LocalSessionHandle, LocalSessionManagerError> {
        self.sessions
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| LocalSessionManagerError::SessionNotFound(id.clone()))
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LocalSessionManagerError {
    #[error("Session not found: {0}")]
    SessionNotFound(SessionId),
    #[error("Session error: {0}")]
    SessionError(#[from] SessionError),
    #[error("Invalid event id: {0}")]
    InvalidEventId(#[from] EventIdParseError),
}
impl SessionManager for LocalSessionManager {
    type Error = LocalSessionManagerError;
    type Transport = WorkerTransport<LocalSessionWorker>;
    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        let id = session_id();
        let (handle, worker) = create_local_session_with_event_store(
            id.clone(),
            self.session_config.clone(),
            self.event_store.clone(),
        );
        self.sessions.write().await.insert(id.clone(), handle);
        Ok((id, WorkerTransport::spawn(worker)))
    }
    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        let handle = self.session_handle(id).await?;
        let response = handle.initialize(message).await?;
        Ok(response)
    }
    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        let handle = {
            let mut sessions = self.sessions.write().await;
            sessions.remove(id)
        };
        if let Some(handle) = handle {
            match handle.close().await {
                // Worker already exited — nothing left to clean up.
                Ok(()) | Err(SessionError::SessionServiceTerminated) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        let sessions = self.sessions.read().await;
        Ok(sessions.contains_key(id))
    }
    fn is_session_gone(&self, error: &Self::Error) -> bool {
        matches!(
            error,
            LocalSessionManagerError::SessionNotFound(_)
                | LocalSessionManagerError::SessionError(SessionError::SessionServiceTerminated)
        )
    }
    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        let handle = self.session_handle(id).await?;
        let receiver = handle.establish_request_wise_channel().await?;
        let http_request_id = receiver.http_request_id;
        handle.push_message(message, http_request_id).await?;
        Ok(ReceiverStream::new(receiver.inner))
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        let handle = self.session_handle(id).await?;
        let receiver = handle.establish_common_channel().await?;
        Ok(ReceiverStream::new(receiver.inner))
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        if let Some(event_store) = &self.event_store {
            let stream = event_store
                .replay_events_after(&last_event_id)
                .await
                .map_err(SessionError::EventStore)?;
            return Ok(stream.left_stream());
        }
        let handle = self.session_handle(id).await?;
        let receiver = handle.resume(last_event_id.parse()?).await?;
        Ok(ReceiverStream::new(receiver.inner).right_stream())
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        let handle = self.session_handle(id).await?;
        handle.push_message(message, None).await?;
        Ok(())
    }

    async fn restore_session(
        &self,
        id: SessionId,
    ) -> Result<RestoreOutcome<Self::Transport>, Self::Error> {
        let mut sessions = self.sessions.write().await;
        if sessions.contains_key(&id) {
            // A concurrent request already restored this session.
            return Ok(RestoreOutcome::AlreadyPresent);
        }
        let (handle, worker) = create_local_session_with_event_store(
            id.clone(),
            self.session_config.clone(),
            self.event_store.clone(),
        );
        sessions.insert(id, handle);
        Ok(RestoreOutcome::Restored(WorkerTransport::spawn(worker)))
    }

    fn event_store(&self) -> Option<Arc<dyn EventStore>> {
        self.event_store.clone()
    }
}

/// `<index>/request_id>`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EventId {
    http_request_id: Option<HttpRequestId>,
    index: usize,
}

impl EventId {
    /// The index of the first event to replay on resume. `Last-Event-ID`
    /// names the last event the client received, so replay starts after it.
    fn next_index(&self) -> usize {
        self.index.saturating_add(1)
    }
}

impl std::fmt::Display for EventId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.index)?;
        match &self.http_request_id {
            Some(http_request_id) => write!(f, "/{http_request_id}"),
            None => write!(f, ""),
        }
    }
}

#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub enum EventIdParseError {
    #[error("Invalid index: {0}")]
    InvalidIndex(ParseIntError),
    #[error("Invalid numeric request id: {0}")]
    InvalidNumericRequestId(ParseIntError),
    #[error("Missing request id type")]
    InvalidRequestIdType,
    #[error("Missing request id")]
    MissingRequestId,
}

impl std::str::FromStr for EventId {
    type Err = EventIdParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some((index, request_id)) = s.split_once("/") {
            let index = usize::from_str(index).map_err(EventIdParseError::InvalidIndex)?;
            let request_id = u64::from_str(request_id).map_err(EventIdParseError::InvalidIndex)?;
            Ok(EventId {
                http_request_id: Some(request_id),
                index,
            })
        } else {
            let index = usize::from_str(s).map_err(EventIdParseError::InvalidIndex)?;
            Ok(EventId {
                http_request_id: None,
                index,
            })
        }
    }
}

use super::{
    EventStore, EventStoreError, RestoreOutcome, ServerSseMessage, SessionManager, StreamId,
};

/// Resolves once a queued message has left its stream's queue, with the outcome.
type Delivery = oneshot::Receiver<Result<(), SessionError>>;

/// What a stream is asked to send.
enum Outgoing {
    Message(Box<ServerJsonRpcMessage>),
    Priming(Duration),
    /// An event the event store already holds.
    Stored(Box<ServerSseMessage>),
    /// The event store rejected the event; the sender is told in its turn.
    Failed(SessionError),
    /// Nothing to send; only the [`AfterSend`] step, in order with the messages before it.
    Nothing,
}

/// A step to take once an [`Outgoing`] has been sent.
enum AfterSend {
    Nothing,
    /// The message was the final response of its request.
    CompleteRequest(HttpRequestId),
    /// Drop the sender so the stream ends.
    CloseStream(StreamKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamKey {
    Request(HttpRequestId),
    Common,
}

/// A send that is waiting for room on a stream whose client is not reading it.
struct Queued {
    outgoing: Outgoing,
    after: AfterSend,
    done: oneshot::Sender<Result<(), SessionError>>,
}

struct CachedTx {
    tx: Sender<ServerSseMessage>,
    /// Sends the stream's channel had no room for. The worker must never wait on a stream, so a
    /// client that stops reading one stream cannot hold up the rest of the session. The sender
    /// of a queued message waits for its [`Delivery`] instead. The queue has no cap of its own:
    /// it holds the sends that are in flight, each one owned by a sender that is waiting.
    pending: VecDeque<Queued>,
    cache: VecDeque<ServerSseMessage>,
    http_request_id: Option<HttpRequestId>,
    capacity: usize,
    starting_index: usize,
    stream_id: StreamId,
    event_store: Option<Arc<dyn EventStore>>,
}

impl CachedTx {
    fn new(
        tx: Sender<ServerSseMessage>,
        http_request_id: Option<HttpRequestId>,
        starting_index: usize,
        stream_id: StreamId,
        event_store: Option<Arc<dyn EventStore>>,
    ) -> Self {
        Self {
            pending: VecDeque::new(),
            cache: VecDeque::with_capacity(tx.capacity()),
            capacity: tx.capacity(),
            tx,
            http_request_id,
            starting_index,
            stream_id,
            event_store,
        }
    }
    fn new_common(
        tx: Sender<ServerSseMessage>,
        session_id: &SessionId,
        event_store: Option<Arc<dyn EventStore>>,
    ) -> Self {
        // Index 0 is the priming event that opens a standalone stream, which
        // is not cached. Events start at 1, so `Last-Event-ID: 0` always
        // means that no event has been read yet.
        Self::new(tx, None, 1, format!("{session_id}:common"), event_store)
    }

    /// Whether a send gets through now: the channel has room, or has no receiver left.
    fn has_room(&self) -> bool {
        self.tx.is_closed() || self.tx.capacity() > 0
    }

    /// Moves the stream to a new connection of the client. A disconnect that is still queued
    /// was meant for the old connection, which ends here, so it is done: its sender is answered
    /// and the messages queued around it go out on the new connection. Returns whether there
    /// was one.
    fn reconnect(&mut self, tx: Sender<ServerSseMessage>) -> bool {
        self.tx = tx;
        let queued = self.pending.len();
        for item in std::mem::take(&mut self.pending) {
            if matches!(item.after, AfterSend::CloseStream(_)) {
                let _ = item.done.send(Ok(()));
            } else {
                self.pending.push_back(item);
            }
        }
        self.pending.len() < queued
    }

    fn next_event_id(&self) -> EventId {
        let index = self.cache.back().map_or(self.starting_index, |m| {
            m.event_id
                .as_deref()
                .unwrap_or_default()
                .parse::<EventId>()
                .expect("valid event id")
                .index
                + 1
        });
        EventId {
            http_request_id: self.http_request_id,
            index,
        }
    }

    async fn send(&mut self, message: ServerJsonRpcMessage) -> Result<(), SessionError> {
        self.store_cache_and_send(ServerSseMessage::from_message(message))
            .await
    }

    async fn send_priming(&mut self, retry: Duration) -> Result<(), SessionError> {
        self.store_cache_and_send(ServerSseMessage::retry(retry))
            .await
    }

    /// With an event store, stores a message before it is queued, so a client that resumes
    /// from the store gets it even while its stream is full.
    async fn store(&mut self, outgoing: Outgoing) -> Outgoing {
        let Some(event_store) = &self.event_store else {
            return outgoing;
        };
        let mut event = match outgoing {
            Outgoing::Message(message) => ServerSseMessage::from_message(*message),
            Outgoing::Priming(retry) => ServerSseMessage::retry(retry),
            other => return other,
        };
        match event_store.store_event(&self.stream_id, &event).await {
            Ok(event_id) => {
                event.event_id = Some(event_id);
                Outgoing::Stored(Box::new(event))
            }
            Err(e) => Outgoing::Failed(SessionError::EventStore(e)),
        }
    }

    async fn store_cache_and_send(
        &mut self,
        mut event: ServerSseMessage,
    ) -> Result<(), SessionError> {
        let event_id = if let Some(event_store) = &self.event_store {
            event_store
                .store_event(&self.stream_id, &event)
                .await
                .map_err(SessionError::EventStore)?
        } else {
            self.next_event_id().to_string()
        };
        event.event_id = Some(event_id);
        self.cache_and_send(event).await;
        Ok(())
    }

    async fn cache_and_send(&mut self, message: ServerSseMessage) {
        if self.cache.len() >= self.capacity {
            self.cache.pop_front();
            self.cache.push_back(message.clone());
        } else {
            self.cache.push_back(message.clone());
        }
        let _ = self.tx.send(message).await.inspect_err(|e| {
            let event_id = &e.0.event_id;
            tracing::trace!(?event_id, "trying to send message in a closed session")
        });
    }

    /// Replays the cached events whose index is at least `from_index`.
    async fn sync(&mut self, from_index: usize) -> Result<(), SessionError> {
        let Some(front) = self.cache.front() else {
            return Ok(());
        };
        let front_event_id = front
            .event_id
            .as_deref()
            .unwrap_or_default()
            .parse::<EventId>()?;
        let sync_index = from_index.saturating_sub(front_event_id.index);
        if sync_index > self.cache.len() {
            // invalid index
            return Err(SessionError::InvalidEventId);
        }
        for message in self.cache.iter().skip(sync_index) {
            let send_result = self.tx.send(message.clone()).await;
            if send_result.is_err() {
                let event_id: EventId = message.event_id.as_deref().unwrap_or_default().parse()?;
                return Err(SessionError::ChannelClosed(Some(event_id.index as u64)));
            }
        }
        Ok(())
    }
}

struct HttpRequestWise {
    resources: HashSet<ResourceKey>,
    tx: CachedTx,
    completed_at: Option<Instant>,
}

type HttpRequestId = u64;
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum ResourceKey {
    McpRequestId(RequestId),
    ProgressToken(ProgressToken),
}

pub struct LocalSessionWorker {
    id: SessionId,
    next_http_request_id: HttpRequestId,
    tx_router: HashMap<HttpRequestId, HttpRequestWise>,
    resource_router: HashMap<ResourceKey, HttpRequestId>,
    common: CachedTx,
    /// Shadow senders for secondary SSE streams (e.g. from POST EventSource
    /// reconnections). These keep the HTTP connections alive via SSE keep-alive
    /// without receiving notifications, preventing MCP clients from entering
    /// infinite reconnect loops when multiple EventSource connections compete
    /// to replace the common channel.
    shadow_txs: Vec<Sender<ServerSseMessage>>,
    event_rx: Receiver<SessionEvent>,
    session_config: SessionConfig,
    event_store: Option<Arc<dyn EventStore>>,
    /// Cancelled by [`LocalSessionHandle::close`].
    closing: CancellationToken,
    /// Cancelled once initialization is done; see [`LocalSessionHandle::close`].
    ready: CancellationToken,
    /// Cancels the handle's `worker_done` when the worker is dropped. Declared last, so it is
    /// dropped after every response-stream sender above.
    _done: DropGuard,
}

impl LocalSessionWorker {
    pub fn id(&self) -> &SessionId {
        &self.id
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SessionError {
    #[error("Invalid request id: {0}")]
    DuplicatedRequestId(HttpRequestId),
    #[error("Channel closed: {0:?}")]
    ChannelClosed(Option<HttpRequestId>),
    #[error("Cannot parse event id: {0}")]
    EventIdParseError(#[from] EventIdParseError),
    #[error("Session service terminated")]
    SessionServiceTerminated,
    #[error("Invalid event id")]
    InvalidEventId,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Event store error: {0}")]
    EventStore(#[source] EventStoreError),
}

impl From<SessionError> for std::io::Error {
    fn from(value: SessionError) -> Self {
        match value {
            SessionError::Io(io) => io,
            _ => std::io::Error::other(format!("Session error: {value}")),
        }
    }
}

enum OutboundChannel {
    RequestWise { id: HttpRequestId, close: bool },
    Common,
}
#[derive(Debug)]
#[non_exhaustive]
pub struct StreamableHttpMessageReceiver {
    pub http_request_id: Option<HttpRequestId>,
    pub inner: Receiver<ServerSseMessage>,
}

impl LocalSessionWorker {
    fn complete_request_wise_channel(&mut self, http_request_id: HttpRequestId) {
        let Some(channel) = self.tx_router.get_mut(&http_request_id) else {
            tracing::warn!(http_request_id, "http request wise channel not found");
            return;
        };
        tracing::debug!(http_request_id, "close http request wise channel");
        let resources: Vec<_> = channel.resources.drain().collect();
        channel.completed_at = Some(Instant::now());
        // Close the sender so the client's SSE stream ends,
        // but keep the entry so the cache is available for
        // late resume requests.
        let (closed_tx, _) = tokio::sync::mpsc::channel(1);
        channel.tx.tx = closed_tx;
        self.remove_routes(resources, http_request_id);
    }
    fn remove_routes(
        &mut self,
        resources: impl IntoIterator<Item = ResourceKey>,
        http_request_id: HttpRequestId,
    ) {
        for resource in resources {
            // A newer request may have registered the same progress token since.
            if self.resource_router.get(&resource) == Some(&http_request_id) {
                self.resource_router.remove(&resource);
            }
        }
    }
    fn close_request_wise_channel(&mut self, http_request_id: HttpRequestId) {
        let Some(channel) = self.tx_router.remove(&http_request_id) else {
            return;
        };
        // A final response that was still queued is dropped here and can no longer complete the
        // request. Without one the routes stay, so a later response fails with `ChannelClosed`
        // instead of going to the common stream.
        let has_final_response = channel
            .tx
            .pending
            .iter()
            .any(|queued| matches!(queued.after, AfterSend::CompleteRequest(_)));
        if has_final_response {
            self.remove_routes(channel.resources, http_request_id);
        }
    }
    fn unregister_resource(&mut self, resource: &ResourceKey) {
        let Some(http_request_id) = self.resource_router.remove(resource) else {
            return;
        };
        tracing::trace!(?resource, http_request_id, "unregister resource");
        let Some(channel) = self.tx_router.get(&http_request_id) else {
            tracing::warn!(http_request_id, "http request wise channel not found");
            return;
        };
        if !channel.resources.is_empty() && !matches!(resource, ResourceKey::McpRequestId(_)) {
            return;
        }
        self.complete_request_wise_channel(http_request_id);
    }
    fn register_resource(&mut self, resource: ResourceKey, http_request_id: HttpRequestId) {
        tracing::trace!(?resource, http_request_id, "register resource");
        if let Some(channel) = self.tx_router.get_mut(&http_request_id) {
            channel.resources.insert(resource.clone());
            self.resource_router.insert(resource, http_request_id);
        }
    }
    fn register_request(
        &mut self,
        request: &JsonRpcRequest<ClientRequest>,
        http_request_id: HttpRequestId,
    ) {
        use crate::model::GetMeta;
        self.register_resource(
            ResourceKey::McpRequestId(request.id.clone()),
            http_request_id,
        );
        if let Some(progress_token) = request.request.get_meta().get_progress_token() {
            self.register_resource(
                ResourceKey::ProgressToken(progress_token.clone()),
                http_request_id,
            );
        }
    }
    fn catch_cancellation_notification(
        &mut self,
        notification: &JsonRpcNotification<ClientNotification>,
    ) {
        if let ClientNotification::CancelledNotification(n) = &notification.notification
            && let Some(request_id) = n.params.request_id.clone()
        {
            let resource = ResourceKey::McpRequestId(request_id);
            self.unregister_resource(&resource);
        }
    }
    /// Whether a client is still connected to the stream of an unanswered request.
    fn has_awaited_request(&self) -> bool {
        self.resource_router.iter().any(|(resource, id)| {
            matches!(resource, ResourceKey::McpRequestId(_))
                && self
                    .tx_router
                    .get(id)
                    .is_some_and(|channel| !channel.tx.tx.is_closed())
        })
    }
    /// Whether a client is still connected to a standalone stream.
    fn has_standalone_listener(&self) -> bool {
        !self.common.tx.is_closed() || self.shadow_txs.iter().any(|tx| !tx.is_closed())
    }
    fn next_idle_deadline(&self) -> Option<Instant> {
        self.session_config
            .keep_alive
            .and_then(|keep_alive| Instant::now().checked_add(keep_alive))
    }
    fn evict_expired_channels(&mut self) {
        let ttl = self.session_config.completed_cache_ttl;
        self.tx_router
            .retain(|_, rw| rw.completed_at.is_none_or(|at| at.elapsed() < ttl));
    }
    fn next_completed_eviction_deadline(&self) -> Option<Instant> {
        let ttl = self.session_config.completed_cache_ttl;
        self.tx_router
            .values()
            .filter_map(|rw| rw.completed_at)
            .filter_map(|at| at.checked_add(ttl))
            .min()
    }
    fn next_http_request_id(&mut self) -> HttpRequestId {
        let id = self.next_http_request_id;
        self.next_http_request_id = self.next_http_request_id.wrapping_add(1);
        id
    }
    async fn establish_request_wise_channel(
        &mut self,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let http_request_id = self.next_http_request_id();
        let (tx, rx) = tokio::sync::mpsc::channel(self.session_config.channel_capacity);
        let mut cached_tx = CachedTx::new(
            tx,
            Some(http_request_id),
            0,
            uuid::Uuid::new_v4().to_string(),
            self.event_store.clone(),
        );
        if let Some(retry) = self.session_config.sse_retry {
            cached_tx.send_priming(retry).await?;
        }
        self.tx_router.insert(
            http_request_id,
            HttpRequestWise {
                resources: Default::default(),
                tx: cached_tx,
                completed_at: None,
            },
        );
        tracing::debug!(http_request_id, "establish new request wise channel");
        Ok(StreamableHttpMessageReceiver {
            http_request_id: Some(http_request_id),
            inner: rx,
        })
    }
    fn resolve_outbound_channel(&self, message: &ServerJsonRpcMessage) -> OutboundChannel {
        match &message {
            // SEP-2260: requests carrying an OriginatingRequestId marker ride the
            // originating request's SSE stream, never the standalone GET stream.
            ServerJsonRpcMessage::Request(json_rpc_request) => {
                use crate::model::GetExtensions;
                let originating = json_rpc_request
                    .request
                    .extensions()
                    .get::<crate::service::OriginatingRequestId>();
                match originating {
                    Some(originating) => match self
                        .resource_router
                        .get(&ResourceKey::McpRequestId(originating.0.clone()))
                    {
                        Some(id) => OutboundChannel::RequestWise {
                            id: *id,
                            close: false,
                        },
                        None => {
                            tracing::warn!(
                                originating_request_id = %originating.0,
                                "associated server request could not be routed to its \
                                 originating stream (request completed or association \
                                 lost); falling back to standalone stream"
                            );
                            OutboundChannel::Common
                        }
                    },
                    None => OutboundChannel::Common,
                }
            }
            ServerJsonRpcMessage::Notification(JsonRpcNotification {
                notification:
                    ServerNotification::ProgressNotification(Notification {
                        params: ProgressNotificationParam { progress_token, .. },
                        ..
                    }),
                ..
            }) => {
                let id = self
                    .resource_router
                    .get(&ResourceKey::ProgressToken(progress_token.clone()));

                if let Some(id) = id {
                    OutboundChannel::RequestWise {
                        id: *id,
                        close: false,
                    }
                } else {
                    OutboundChannel::Common
                }
            }
            ServerJsonRpcMessage::Notification(JsonRpcNotification {
                notification:
                    ServerNotification::CancelledNotification(Notification {
                        params: CancelledNotificationParam { request_id, .. },
                        ..
                    }),
                ..
            }) => {
                if let Some(req_id) = request_id {
                    if let Some(id) = self
                        .resource_router
                        .get(&ResourceKey::McpRequestId(req_id.clone()))
                    {
                        OutboundChannel::RequestWise {
                            id: *id,
                            close: false,
                        }
                    } else {
                        OutboundChannel::Common
                    }
                } else {
                    OutboundChannel::Common
                }
            }
            ServerJsonRpcMessage::Notification(_) => OutboundChannel::Common,
            ServerJsonRpcMessage::Response(json_rpc_response) => {
                if let Some(id) = self
                    .resource_router
                    .get(&ResourceKey::McpRequestId(json_rpc_response.id.clone()))
                {
                    OutboundChannel::RequestWise {
                        id: *id,
                        close: true,
                    }
                } else {
                    OutboundChannel::Common
                }
            }
            ServerJsonRpcMessage::Error(json_rpc_error) => {
                if let Some(id) = json_rpc_error.id.clone().and_then(|rid| {
                    self.resource_router
                        .get(&ResourceKey::McpRequestId(rid))
                        .copied()
                }) {
                    OutboundChannel::RequestWise { id, close: true }
                } else {
                    OutboundChannel::Common
                }
            }
        }
    }
    fn cached_tx_mut(&mut self, key: StreamKey) -> Option<&mut CachedTx> {
        match key {
            StreamKey::Request(id) => self.tx_router.get_mut(&id).map(|rw| &mut rw.tx),
            StreamKey::Common => Some(&mut self.common),
        }
    }
    /// Queues a send for a stream, behind everything already waiting for it.
    async fn queue(
        &mut self,
        key: StreamKey,
        outgoing: Outgoing,
        after: AfterSend,
    ) -> Result<Delivery, SessionError> {
        let cached_tx = self
            .cached_tx_mut(key)
            .ok_or(SessionError::ChannelClosed(match key {
                StreamKey::Request(id) => Some(id),
                StreamKey::Common => None,
            }))?;
        let outgoing = cached_tx.store(outgoing).await;
        let (done, delivery) = oneshot::channel();
        cached_tx.pending.push_back(Queued {
            outgoing,
            after,
            done,
        });
        Ok(delivery)
    }
    /// Sends the queued messages of a stream for as long as it has room.
    async fn flush(&mut self, key: StreamKey) {
        loop {
            let Some(cached_tx) = self.cached_tx_mut(key) else {
                return;
            };
            let Some(front) = cached_tx.pending.front() else {
                return;
            };
            // Ending a stream or reporting a failure sends nothing, so it needs no room.
            let sends_nothing = matches!(front.outgoing, Outgoing::Nothing | Outgoing::Failed(_));
            if !sends_nothing && !cached_tx.has_room() {
                return;
            }
            let Some(Queued {
                outgoing,
                after,
                done,
            }) = cached_tx.pending.pop_front()
            else {
                return;
            };
            let result = match outgoing {
                Outgoing::Message(message) => cached_tx.send(*message).await,
                Outgoing::Priming(retry) => cached_tx.send_priming(retry).await,
                Outgoing::Stored(event) => {
                    cached_tx.cache_and_send(*event).await;
                    Ok(())
                }
                Outgoing::Failed(e) => Err(e),
                Outgoing::Nothing => Ok(()),
            };
            match after {
                AfterSend::Nothing => {}
                // The request ends with its final response, also when that response could not
                // be stored: its sender is told, and the stream must not stay open.
                AfterSend::CompleteRequest(id) => self.complete_request_wise_channel(id),
                AfterSend::CloseStream(key) => {
                    if result.is_ok() {
                        self.close_stream(key);
                    }
                }
            }
            let _ = done.send(result);
        }
    }
    /// Ends a stream by dropping its sender.
    fn close_stream(&mut self, key: StreamKey) {
        tracing::debug!(?key, "closed SSE stream for server-initiated disconnection");
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        match key {
            StreamKey::Request(id) => {
                if let Some(request_wise) = self.tx_router.get_mut(&id) {
                    request_wise.tx.tx = tx;
                }
            }
            StreamKey::Common => {
                self.common.tx = tx;
                // Also close all shadow streams
                self.shadow_txs.clear();
            }
        }
    }
    /// Resolves with the first stream that has queued sends and room for them.
    async fn wait_for_room(
        tx_router: &HashMap<HttpRequestId, HttpRequestWise>,
        common: &CachedTx,
    ) -> StreamKey {
        async fn room(cached_tx: &CachedTx, key: StreamKey) -> StreamKey {
            // A closed channel resolves at once as well. Only the worker sends on the
            // channel, so the room is still there when the permit is dropped.
            let _ = cached_tx.tx.reserve().await;
            key
        }
        let mut waiting = FuturesUnordered::new();
        for (id, request_wise) in tx_router {
            if !request_wise.tx.pending.is_empty() {
                waiting.push(room(&request_wise.tx, StreamKey::Request(*id)));
            }
        }
        if !common.pending.is_empty() {
            waiting.push(room(common, StreamKey::Common));
        }
        match waiting.next().await {
            Some(key) => key,
            None => std::future::pending().await,
        }
    }
    /// Routes a message of the service to its stream. The message is sent as soon as the stream
    /// has room for it. The returned [`Delivery`] resolves then, so the sender can wait for it
    /// without the session worker waiting too.
    async fn handle_server_message(
        &mut self,
        message: ServerJsonRpcMessage,
    ) -> Result<Delivery, SessionError> {
        let (key, after) = match self.resolve_outbound_channel(&message) {
            OutboundChannel::RequestWise { id, close } => {
                if !self.tx_router.contains_key(&id) {
                    return Err(SessionError::ChannelClosed(Some(id)));
                }
                let after = if close {
                    AfterSend::CompleteRequest(id)
                } else {
                    AfterSend::Nothing
                };
                (StreamKey::Request(id), after)
            }
            OutboundChannel::Common => (StreamKey::Common, AfterSend::Nothing),
        };
        let delivery = self
            .queue(key, Outgoing::Message(Box::new(message)), after)
            .await?;
        self.flush(key).await;
        Ok(delivery)
    }
    async fn resume(
        &mut self,
        last_event_id: EventId,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        self.evict_expired_channels();
        // Clean up closed shadow senders before processing
        self.shadow_txs.retain(|tx| !tx.is_closed());

        match last_event_id.http_request_id {
            Some(http_request_id) => {
                let request_wise = self
                    .tx_router
                    .get_mut(&http_request_id)
                    .ok_or(SessionError::ChannelClosed(Some(http_request_id)))?;
                let is_completed = request_wise.completed_at.is_some();
                let (tx, rx) = tokio::sync::mpsc::channel(self.session_config.channel_capacity);
                request_wise.tx.reconnect(tx);
                request_wise.tx.sync(last_event_id.next_index()).await?;
                if is_completed {
                    // Drop the sender after replaying so the stream ends
                    // instead of hanging indefinitely.
                    let (closed_tx, _) = tokio::sync::mpsc::channel(1);
                    request_wise.tx.tx = closed_tx;
                }
                Ok(StreamableHttpMessageReceiver {
                    http_request_id: Some(http_request_id),
                    inner: rx,
                })
            }
            None => {
                self.resume_or_shadow_common(Some(last_event_id.next_index()))
                    .await
            }
        }
    }

    async fn establish_common_channel(
        &mut self,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        // A new stream has read nothing: replay the whole cache.
        let from_index = self.event_store.is_none().then_some(0);
        self.resume_or_shadow_common(from_index).await
    }

    /// Resume the common channel, or create a shadow stream if the primary is
    /// still active.
    ///
    /// When the primary common channel is dead (receiver dropped), replace it
    /// so this stream becomes the new primary notification channel. Cached
    /// messages are replayed from `from_index` so the client receives
    /// any events it missed (including server-initiated requests).
    ///
    /// When the primary is still active, create a "shadow" stream — an idle SSE
    /// connection kept alive by keep-alive pings. This prevents multiple
    /// EventSource connections (e.g. from POST response reconnections) from
    /// killing each other by repeatedly replacing the common channel sender.
    async fn resume_or_shadow_common(
        &mut self,
        from_index: Option<usize>,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let is_replacing_dead_primary = self.common.tx.is_closed();
        let capacity = if is_replacing_dead_primary {
            self.session_config.channel_capacity
        } else {
            1 // Shadow streams only need keep-alive pings
        };
        let (tx, rx) = tokio::sync::mpsc::channel(capacity);
        if is_replacing_dead_primary {
            // Primary common channel is dead — replace it.
            tracing::debug!("Replacing dead common channel with new primary");
            if self.common.reconnect(tx) {
                // The disconnect also covers the shadow streams.
                self.shadow_txs.clear();
            }
            if let Some(from_index) = from_index {
                self.common.sync(from_index).await?;
            }
        } else {
            // Primary common channel is still active. Create a shadow stream
            // that stays alive via SSE keep-alive but doesn't receive
            // notifications. This prevents competing EventSource connections
            // from killing each other's channels.
            const MAX_SHADOW_STREAMS: usize = 32;

            if self.shadow_txs.len() >= MAX_SHADOW_STREAMS {
                tracing::warn!(
                    shadow_count = self.shadow_txs.len(),
                    "Shadow stream limit reached, dropping oldest"
                );
                self.shadow_txs.remove(0);
            }
            tracing::debug!(
                shadow_count = self.shadow_txs.len(),
                "Common channel active, creating shadow stream"
            );
            self.shadow_txs.push(tx);
        }
        Ok(StreamableHttpMessageReceiver {
            http_request_id: None,
            inner: rx,
        })
    }

    /// Ends a stream after the messages queued for it, with a priming event first if
    /// `retry_interval` is set. The returned [`Delivery`] resolves once the stream is closed.
    async fn close_sse_stream(
        &mut self,
        http_request_id: Option<HttpRequestId>,
        retry_interval: Option<Duration>,
    ) -> Result<Delivery, SessionError> {
        let key = match http_request_id {
            // Close a request-wise stream
            Some(id) => {
                self.tx_router
                    .get(&id)
                    .filter(|rw| rw.completed_at.is_none())
                    .ok_or(SessionError::ChannelClosed(Some(id)))?;
                StreamKey::Request(id)
            }
            // Close the standalone (common) stream
            None => StreamKey::Common,
        };
        let outgoing = match retry_interval {
            Some(interval) => Outgoing::Priming(interval),
            None => Outgoing::Nothing,
        };
        let delivery = self
            .queue(key, outgoing, AfterSend::CloseStream(key))
            .await?;
        self.flush(key).await;
        Ok(delivery)
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum SessionEvent {
    ClientMessage {
        message: ClientJsonRpcMessage,
        http_request_id: Option<HttpRequestId>,
    },
    EstablishRequestWiseChannel {
        responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    },
    CloseRequestWiseChannel {
        id: HttpRequestId,
        responder: oneshot::Sender<Result<(), SessionError>>,
    },
    Resume {
        last_event_id: EventId,
        responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    },
    InitializeRequest {
        request: ClientJsonRpcMessage,
        responder: oneshot::Sender<Result<ServerJsonRpcMessage, SessionError>>,
    },
    Close,
    CloseSseStream {
        /// The HTTP request ID to close. If `None`, closes the standalone (common) stream.
        http_request_id: Option<HttpRequestId>,
        /// Optional retry interval. If provided, a priming event is sent before closing.
        retry_interval: Option<Duration>,
        responder: oneshot::Sender<Result<(), SessionError>>,
    },
    EstablishCommonChannel {
        responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    },
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum SessionQuitReason {
    ServiceTerminated,
    ClientTerminated,
    ExpectInitializeRequest,
    ExpectInitializeResponse,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct LocalSessionHandle {
    id: SessionId,
    // after all event_tx drop, inner task will be terminated
    event_tx: Sender<SessionEvent>,
    closing: CancellationToken,
    /// Cancelled by the worker once the session is initialized (it then takes session events).
    ready: CancellationToken,
    worker_done: CancellationToken,
}

impl LocalSessionHandle {
    /// Get the session id
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// Close the session. For an initialized session, returns once the session worker has
    /// ended and dropped every response stream of the session, so nothing more is written for it
    /// after the return. Before initialization it does not wait (a pending `initialize` still
    /// gets its response).
    pub async fn close(&self) -> Result<(), SessionError> {
        self.closing.cancel();
        if self.ready.is_cancelled() {
            self.worker_done.cancelled().await;
            return Ok(());
        }
        self.event_tx
            .send(SessionEvent::Close)
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        Ok(())
    }

    /// Send a message to the session
    pub async fn push_message(
        &self,
        message: ClientJsonRpcMessage,
        http_request_id: Option<HttpRequestId>,
    ) -> Result<(), SessionError> {
        self.event_tx
            .send(SessionEvent::ClientMessage {
                message,
                http_request_id,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        Ok(())
    }

    /// establish a channel for a http-request, the corresponded message from server will be
    /// sent through this channel. The channel will be closed when the request is completed,
    /// or you can close it manually by calling [`LocalSessionHandle::close_request_wise_channel`].
    pub async fn establish_request_wise_channel(
        &self,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::EstablishRequestWiseChannel { responder: tx })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// close the http-request wise channel.
    pub async fn close_request_wise_channel(
        &self,
        request_id: HttpRequestId,
    ) -> Result<(), SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::CloseRequestWiseChannel {
                id: request_id,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Establish a common channel for general purpose messages.
    pub async fn establish_common_channel(
        &self,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::EstablishCommonChannel { responder: tx })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Resume streaming response by the last event id. This is suitable for both request wise and common channel.
    pub async fn resume(
        &self,
        last_event_id: EventId,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::Resume {
                last_event_id,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Send an initialize request to the session. And wait for the initialized response.
    ///
    /// This is used to establish a session with the server.
    pub async fn initialize(
        &self,
        request: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::InitializeRequest {
                request,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Close an SSE stream for a specific request.
    ///
    /// This closes the SSE connection for a POST request stream, but keeps the session
    /// and message cache active. Clients can reconnect using the `Last-Event-ID` header
    /// via a GET request to resume receiving messages.
    ///
    /// # Arguments
    ///
    /// * `http_request_id` - The HTTP request ID of the stream to close
    /// * `retry_interval` - Optional retry interval. If provided, a priming event is sent
    pub async fn close_sse_stream(
        &self,
        http_request_id: HttpRequestId,
        retry_interval: Option<Duration>,
    ) -> Result<(), SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::CloseSseStream {
                http_request_id: Some(http_request_id),
                retry_interval,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Close the standalone SSE stream.
    ///
    /// This closes the standalone SSE connection (established via GET request),
    /// but keeps the session and message cache active. Clients can reconnect using
    /// the `Last-Event-ID` header via a GET request to resume receiving messages.
    ///
    /// # Arguments
    ///
    /// * `retry_interval` - Optional retry interval. If provided, a priming event is sent
    pub async fn close_standalone_sse_stream(
        &self,
        retry_interval: Option<Duration>,
    ) -> Result<(), SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::CloseSseStream {
                http_request_id: None,
                retry_interval,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }
}

pub type SessionTransport = WorkerTransport<LocalSessionWorker>;

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LocalSessionWorkerError {
    #[error("transport terminated")]
    TransportTerminated,
    #[error("unexpected message: {0:?}")]
    UnexpectedEvent(SessionEvent),
    #[error("fail to send initialize request {0}")]
    FailToSendInitializeRequest(SessionError),
    #[error("fail to handle message: {0}")]
    FailToHandleMessage(SessionError),
    #[error("init timeout after {}ms", _0.as_millis())]
    InitTimeout(Duration),
    #[error("Transport closed")]
    TransportClosed,
    #[error("Tokio join error {0}")]
    TokioJoinError(#[from] tokio::task::JoinError),
}
impl Worker for LocalSessionWorker {
    type Error = LocalSessionWorkerError;
    type Role = RoleServer;
    fn err_closed() -> Self::Error {
        LocalSessionWorkerError::TransportClosed
    }
    fn err_join(e: tokio::task::JoinError) -> Self::Error {
        LocalSessionWorkerError::TokioJoinError(e)
    }
    fn config(&self) -> crate::transport::worker::WorkerConfig {
        crate::transport::worker::WorkerConfig {
            name: Some(format!("streamable-http-session-{}", self.id)),
            channel_buffer_capacity: self.session_config.channel_capacity,
        }
    }
    #[instrument(name = "streamable_http_session", skip_all, fields(id = self.id.as_ref()))]
    async fn run(
        mut self,
        mut context: WorkerContext<Self>,
    ) -> Result<(), WorkerQuitReason<Self::Error>> {
        enum InnerEvent {
            FromHttpService(SessionEvent),
            FromHandler(WorkerSendRequest<LocalSessionWorker>),
            StreamReady(StreamKey),
        }
        let init_timeout = self.session_config.init_timeout.unwrap_or(Duration::MAX);
        let evt = tokio::select! {
            evt = self.event_rx.recv() => evt.ok_or_else(|| {
                WorkerQuitReason::fatal(
                    LocalSessionWorkerError::TransportTerminated,
                    "get initialize request",
                )
            })?,
            _ = context.cancellation_token.cancelled() => {
                return Err(WorkerQuitReason::Cancelled);
            }
            _ = tokio::time::sleep(init_timeout) => {
                return Err(WorkerQuitReason::fatal(
                    LocalSessionWorkerError::InitTimeout(init_timeout),
                    "waiting for initialize request",
                ));
            }
        };
        let SessionEvent::InitializeRequest { request, responder } = evt else {
            return Err(WorkerQuitReason::fatal(
                LocalSessionWorkerError::UnexpectedEvent(evt),
                "get initialize request",
            ));
        };
        context.send_to_handler(request).await?;
        let send_initialize_response = context.recv_from_handler().await?;
        responder
            .send(Ok(send_initialize_response.message))
            .map_err(|_| {
                WorkerQuitReason::fatal(
                    LocalSessionWorkerError::FailToSendInitializeRequest(
                        SessionError::SessionServiceTerminated,
                    ),
                    "send initialize response",
                )
            })?;
        send_initialize_response
            .responder
            .send(Ok(()))
            .map_err(|_| WorkerQuitReason::HandlerTerminated)?;
        let ct = context.cancellation_token.clone();
        let closing = self.closing.clone();
        // Set before the first check below: a `close()` that saw it unset has already
        // cancelled `closing`, so the check ends the worker before it takes any event.
        self.ready.cancel();
        let mut idle_deadline = self.next_idle_deadline();
        // Answers to the sends of the service that wait for room on a stream.
        let mut deliveries: FuturesUnordered<BoxFuture<'static, ()>> = FuturesUnordered::new();
        loop {
            if closing.is_cancelled() {
                return Err(WorkerQuitReason::TransportClosed);
            }
            self.evict_expired_channels();
            let next_eviction = self.next_completed_eviction_deadline();
            let event = tokio::select! {
                event = self.event_rx.recv() => {
                    if let Some(event) = event {
                        InnerEvent::FromHttpService(event)
                    } else {
                        return Err(WorkerQuitReason::fatal(LocalSessionWorkerError::TransportTerminated, "waiting next session event"))
                    }
                },
                from_handler = context.recv_from_handler() => {
                    InnerEvent::FromHandler(from_handler?)
                }
                key = Self::wait_for_room(&self.tx_router, &self.common) => {
                    InnerEvent::StreamReady(key)
                }
                Some(()) = deliveries.next() => {
                    continue;
                }
                _ = ct.cancelled() => {
                    return Err(WorkerQuitReason::Cancelled)
                }
                _ = closing.cancelled() => {
                    return Err(WorkerQuitReason::TransportClosed)
                }
                _ = async {
                    match idle_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if !self.has_standalone_listener() && !self.has_awaited_request() {
                        return Err(WorkerQuitReason::IdleTimeout(
                            self.session_config.keep_alive.unwrap_or(Duration::MAX),
                        ))
                    }
                    idle_deadline = self.next_idle_deadline();
                    continue;
                }
                _ = async {
                    match next_eviction {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    continue;
                }
            };
            idle_deadline = self.next_idle_deadline();
            match event {
                InnerEvent::FromHandler(WorkerSendRequest {
                    message, responder, ..
                }) => {
                    // catch response
                    let to_unregister = match &message {
                        crate::model::JsonRpcMessage::Response(json_rpc_response) => {
                            let request_id = json_rpc_response.id.clone();
                            Some(ResourceKey::McpRequestId(request_id))
                        }
                        crate::model::JsonRpcMessage::Error(json_rpc_error) => {
                            json_rpc_error.id.clone().map(ResourceKey::McpRequestId)
                        }
                        _ => {
                            None
                            // no need to unregister resource
                        }
                    };
                    // The message waits for room on its stream without the worker waiting for
                    // it: only the sender is answered later.
                    let Some(handle_result) = closing
                        .run_until_cancelled(self.handle_server_message(message))
                        .await
                    else {
                        return Err(WorkerQuitReason::TransportClosed);
                    };
                    match handle_result {
                        Ok(delivery) => deliveries.push(Box::pin(async move {
                            let result = delivery
                                .await
                                .unwrap_or(Err(SessionError::ChannelClosed(None)))
                                .map_err(LocalSessionWorkerError::FailToHandleMessage);
                            let _ = responder.send(result).inspect_err(|error| {
                                tracing::warn!(
                                    ?error,
                                    "failed to send message to http service handler"
                                );
                            });
                        })),
                        Err(error) => {
                            let _ = responder
                                .send(Err(LocalSessionWorkerError::FailToHandleMessage(error)))
                                .inspect_err(|error| {
                                    tracing::warn!(
                                        ?error,
                                        "failed to send message to http service handler"
                                    );
                                });
                            // Nothing was queued: a response that found no stream still ends
                            // its request. A queued final response ends it once it is sent.
                            if let Some(to_unregister) = to_unregister {
                                self.unregister_resource(&to_unregister);
                            }
                        }
                    }
                }
                InnerEvent::FromHttpService(SessionEvent::ClientMessage {
                    message: json_rpc_message,
                    http_request_id,
                }) => {
                    match &json_rpc_message {
                        crate::model::JsonRpcMessage::Request(request) => {
                            if let Some(http_request_id) = http_request_id {
                                self.register_request(request, http_request_id)
                            }
                        }
                        crate::model::JsonRpcMessage::Notification(notification) => {
                            self.catch_cancellation_notification(notification)
                        }
                        _ => {}
                    }
                    let Some(send_result) = closing
                        .run_until_cancelled(context.send_to_handler(json_rpc_message))
                        .await
                    else {
                        return Err(WorkerQuitReason::TransportClosed);
                    };
                    send_result?;
                }
                InnerEvent::FromHttpService(SessionEvent::EstablishRequestWiseChannel {
                    responder,
                }) => {
                    // As for the sends above: no awaited step of the loop may hold up a close.
                    let Some(handle_result) = closing
                        .run_until_cancelled(self.establish_request_wise_channel())
                        .await
                    else {
                        return Err(WorkerQuitReason::TransportClosed);
                    };
                    let _ = responder.send(handle_result);
                }
                InnerEvent::FromHttpService(SessionEvent::EstablishCommonChannel { responder }) => {
                    let Some(handle_result) = closing
                        .run_until_cancelled(self.establish_common_channel())
                        .await
                    else {
                        return Err(WorkerQuitReason::TransportClosed);
                    };
                    let _ = responder.send(handle_result);
                }
                InnerEvent::FromHttpService(SessionEvent::CloseRequestWiseChannel {
                    id,
                    responder,
                }) => {
                    self.close_request_wise_channel(id);
                    let _ = responder.send(Ok(()));
                }
                InnerEvent::FromHttpService(SessionEvent::Resume {
                    last_event_id,
                    responder,
                }) => {
                    let Some(handle_result) = closing
                        .run_until_cancelled(self.resume(last_event_id))
                        .await
                    else {
                        return Err(WorkerQuitReason::TransportClosed);
                    };
                    let _ = responder.send(handle_result);
                }
                InnerEvent::FromHttpService(SessionEvent::Close) => {
                    return Err(WorkerQuitReason::TransportClosed);
                }
                InnerEvent::FromHttpService(SessionEvent::CloseSseStream {
                    http_request_id,
                    retry_interval,
                    responder,
                }) => {
                    // The priming event of a disconnect can wait on a full stream that the
                    // client does not read. Only the caller waits for it.
                    let Some(handle_result) = closing
                        .run_until_cancelled(self.close_sse_stream(http_request_id, retry_interval))
                        .await
                    else {
                        return Err(WorkerQuitReason::TransportClosed);
                    };
                    match handle_result {
                        Ok(delivery) => deliveries.push(Box::pin(async move {
                            let result = delivery
                                .await
                                .unwrap_or(Err(SessionError::ChannelClosed(None)));
                            let _ = responder.send(result);
                        })),
                        Err(error) => {
                            let _ = responder.send(Err(error));
                        }
                    }
                }
                InnerEvent::StreamReady(key) => {
                    let flushed = closing.run_until_cancelled(self.flush(key)).await;
                    if flushed.is_none() {
                        return Err(WorkerQuitReason::TransportClosed);
                    }
                }
                _ => {
                    // ignore
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SessionConfig {
    /// the capacity of the channel for the session. Default is 16.
    pub channel_capacity: usize,
    /// The session will be closed after this duration of inactivity.
    /// A standalone (`GET`) stream or an unanswered request extends the
    /// session for as long as the client stays connected to its stream. Once
    /// the client disconnects, the session closes within this duration even
    /// if the request never completes.
    ///
    /// This serves as a safety net for cleaning up sessions whose HTTP
    /// connections have silently dropped (e.g., due to an HTTP/2
    /// `RST_STREAM`). Without a timeout, such sessions become zombies:
    /// the session worker keeps running indefinitely because the session
    /// handle's sender is still held in the session manager, preventing
    /// the worker's event channel from closing.
    ///
    /// Defaults to 5 minutes. Set to `None` to disable (not recommended
    /// for long-running servers behind proxies).
    pub keep_alive: Option<Duration>,
    /// SSE retry interval for priming events on request-wise streams.
    /// When set, the session layer prepends a priming event with the correct
    /// stream-identifying event ID to each request-wise SSE stream.
    /// Default is 3 seconds, matching `StreamableHttpServerConfig::default()`.
    pub sse_retry: Option<Duration>,
    /// How long to retain completed request-wise channel caches for late
    /// resume requests. After this duration, completed entries are evicted
    /// and resume will return an error. Default is 60 seconds.
    pub completed_cache_ttl: Duration,
    /// Maximum duration to wait for the `initialize` request after session
    /// creation. If not received within this window, the session is
    /// terminated. Default is 60 seconds. Set to `None` to disable.
    pub init_timeout: Option<Duration>,
}

impl SessionConfig {
    pub const DEFAULT_CHANNEL_CAPACITY: usize = 16;
    pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(300);
    pub const DEFAULT_SSE_RETRY: Duration = Duration::from_secs(3);
    pub const DEFAULT_COMPLETED_CACHE_TTL: Duration = Duration::from_secs(60);
    pub const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(60);
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            channel_capacity: Self::DEFAULT_CHANNEL_CAPACITY,
            keep_alive: Some(Self::DEFAULT_KEEP_ALIVE),
            sse_retry: Some(Self::DEFAULT_SSE_RETRY),
            completed_cache_ttl: Self::DEFAULT_COMPLETED_CACHE_TTL,
            init_timeout: Some(Self::DEFAULT_INIT_TIMEOUT),
        }
    }
}

/// Create a new session with the given id and configuration.
///
/// This function will return a pair of [`LocalSessionHandle`] and [`LocalSessionWorker`].
///
/// You can run the [`LocalSessionWorker`] as a transport for mcp server. And use the [`LocalSessionHandle`] operate the session.
pub fn create_local_session(
    id: impl Into<SessionId>,
    config: SessionConfig,
) -> (LocalSessionHandle, LocalSessionWorker) {
    create_local_session_with_event_store(id, config, None)
}

fn create_local_session_with_event_store(
    id: impl Into<SessionId>,
    config: SessionConfig,
    event_store: Option<Arc<dyn EventStore>>,
) -> (LocalSessionHandle, LocalSessionWorker) {
    let id = id.into();
    let (event_tx, event_rx) = tokio::sync::mpsc::channel(config.channel_capacity);
    let (common_tx, _) = tokio::sync::mpsc::channel(config.channel_capacity);
    let common = CachedTx::new_common(common_tx, &id, event_store.clone());
    tracing::info!(session_id = ?id, "create new session");
    let closing = CancellationToken::new();
    let ready = CancellationToken::new();
    let worker_done = CancellationToken::new();
    let handle = LocalSessionHandle {
        event_tx,
        id: id.clone(),
        closing: closing.clone(),
        ready: ready.clone(),
        worker_done: worker_done.clone(),
    };
    let session_worker = LocalSessionWorker {
        next_http_request_id: 0,
        id,
        tx_router: HashMap::new(),
        resource_router: HashMap::new(),
        common,
        shadow_txs: Vec::new(),
        event_rx,
        session_config: config.clone(),
        event_store,
        closing,
        ready,
        _done: worker_done.drop_guard(),
    };
    (handle, session_worker)
}

#[cfg(test)]
mod sep2260_routing_tests {
    use super::*;
    use crate::service::OriginatingRequestId;

    fn roots_request(originating: Option<RequestId>) -> ServerJsonRpcMessage {
        #[expect(
            deprecated,
            reason = "roots is SEP-2577-deprecated; any restricted request works here"
        )]
        let mut request = crate::model::ListRootsRequest {
            method: Default::default(),
            extensions: Default::default(),
        };
        if let Some(id) = originating {
            request.extensions.insert(OriginatingRequestId(id));
        }
        ServerJsonRpcMessage::request(
            crate::model::ServerRequest::ListRootsRequest(request),
            RequestId::Number(1000),
        )
    }

    #[tokio::test]
    async fn associated_server_request_routes_to_originating_stream() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let originating_id = RequestId::Number(7);
        worker.register_resource(
            ResourceKey::McpRequestId(originating_id.clone()),
            http_request_id,
        );

        let channel = worker.resolve_outbound_channel(&roots_request(Some(originating_id)));
        assert!(
            matches!(channel, OutboundChannel::RequestWise { id, close: false } if id == http_request_id)
        );
    }

    #[tokio::test]
    async fn unassociated_server_request_routes_to_common_stream() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let _receiver = worker.establish_request_wise_channel().await.unwrap();
        let channel = worker.resolve_outbound_channel(&roots_request(None));
        assert!(matches!(channel, OutboundChannel::Common));
    }

    #[tokio::test]
    async fn associated_request_for_completed_request_falls_back_to_common() {
        // Originating request already unregistered (completion race / re-scoped
        // task op): must fall back to Common, never a closed request-wise channel.
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let originating_id = RequestId::Number(7);
        worker.register_resource(
            ResourceKey::McpRequestId(originating_id.clone()),
            http_request_id,
        );
        worker.unregister_resource(&ResourceKey::McpRequestId(originating_id.clone()));

        let channel = worker.resolve_outbound_channel(&roots_request(Some(originating_id)));
        assert!(matches!(channel, OutboundChannel::Common));
    }
}

#[cfg(test)]
mod completed_channel_resume_tests {
    use super::*;
    use crate::model::{EmptyResult, ErrorData, NumberOrString, ServerResult};

    async fn drain_receiver(mut receiver: StreamableHttpMessageReceiver) -> Vec<ServerSseMessage> {
        let mut events = Vec::new();
        while let Some(msg) = receiver.inner.recv().await {
            events.push(msg);
        }
        events
    }

    struct FailingStore(std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl EventStore for FailingStore {
        async fn store_event(
            &self,
            _stream_id: &str,
            _event: &ServerSseMessage,
        ) -> Result<crate::transport::streamable_http_server::session::EventId, EventStoreError>
        {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                Err("event store is down".into())
            } else {
                Ok("stored".to_owned())
            }
        }

        async fn replay_events_after(
            &self,
            _last_event_id: &str,
        ) -> Result<crate::transport::streamable_http_server::session::EventStream, EventStoreError>
        {
            Err("not used".into())
        }
    }

    #[tokio::test]
    async fn final_response_that_cannot_be_stored_still_completes_its_request() {
        let store = Arc::new(FailingStore(std::sync::atomic::AtomicBool::new(false)));
        let (_handle, mut worker) = create_local_session_with_event_store(
            "test-session",
            SessionConfig::default(),
            Some(store.clone()),
        );
        let receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let req_id = RequestId::Number(2);
        worker.register_resource(ResourceKey::McpRequestId(req_id.clone()), http_request_id);

        store.0.store(true, std::sync::atomic::Ordering::SeqCst);
        let delivery = worker
            .handle_server_message(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id,
            ))
            .await
            .unwrap();
        // The sender is told that the response was not sent.
        assert!(delivery.await.unwrap().is_err());

        // The request still ends: its stream must not stay open with nothing left to send.
        assert!(worker.resource_router.is_empty());
        assert!(
            worker
                .tx_router
                .get(&http_request_id)
                .is_some_and(|ch| ch.completed_at.is_some())
        );
    }

    #[tokio::test]
    async fn store_failure_behind_a_full_stream_completes_without_waiting_for_room() {
        let store = Arc::new(FailingStore(std::sync::atomic::AtomicBool::new(false)));
        let config = SessionConfig {
            channel_capacity: 1,
            ..Default::default()
        };
        let (_handle, mut worker) =
            create_local_session_with_event_store("test-session", config, Some(store.clone()));
        let receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let req_id = RequestId::Number(2);
        worker.register_resource(ResourceKey::McpRequestId(req_id.clone()), http_request_id);
        // Fill the stream, unless opening it already did.
        if worker.tx_router[&http_request_id].tx.has_room() {
            let filler = ServerSseMessage::retry(Duration::from_secs(1));
            let tx = &worker.tx_router[&http_request_id].tx.tx;
            tx.try_send(filler).unwrap();
        }

        store.0.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut delivery = worker
            .handle_server_message(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id,
            ))
            .await
            .unwrap();
        assert!(delivery.try_recv().unwrap().is_err());
        assert!(worker.tx_router[&http_request_id].completed_at.is_some());
    }

    #[tokio::test]
    async fn completed_request_wise_channel_retains_cache_for_resume_within_ttl() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        assert_eq!(http_request_id, 0);

        let req_id = RequestId::Number(2);
        worker.register_resource(ResourceKey::McpRequestId(req_id.clone()), http_request_id);
        worker.register_resource(
            ResourceKey::ProgressToken(ProgressToken(NumberOrString::Number(9))),
            http_request_id,
        );

        worker
            .handle_server_message(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id.clone(),
            ))
            .await
            .unwrap();

        let initial_events = drain_receiver(receiver).await;
        assert_eq!(initial_events.len(), 2);
        assert_eq!(initial_events[0].event_id.as_deref(), Some("0/0"));
        assert_eq!(initial_events[1].event_id.as_deref(), Some("1/0"));
        assert!(matches!(
            initial_events[1].message.as_deref(),
            Some(ServerJsonRpcMessage::Response(resp)) if resp.id == req_id
        ));

        assert!(worker.resource_router.is_empty());
        assert!(
            worker
                .tx_router
                .get(&http_request_id)
                .is_some_and(|ch| ch.completed_at.is_some())
        );

        let close_err = worker
            .close_sse_stream(Some(http_request_id), Some(Duration::from_secs(1)))
            .await
            .unwrap_err();
        assert!(matches!(close_err, SessionError::ChannelClosed(Some(0))));

        let resumed = worker
            .resume(EventId {
                http_request_id: Some(http_request_id),
                index: 0,
            })
            .await
            .unwrap();
        let replayed = drain_receiver(resumed).await;
        assert!(
            replayed
                .iter()
                .all(|ev| ev.retry != Some(Duration::from_secs(1))),
            "closing an already-completed channel must not append priming events"
        );
        assert!(
            replayed.iter().any(|ev| {
                ev.event_id.as_deref() == Some("1/0")
                    && matches!(
                        ev.message.as_deref(),
                        Some(ServerJsonRpcMessage::Response(resp)) if resp.id == req_id
                    )
            }),
            "expected response 1/0 to be replayed on resume, got: {replayed:?}"
        );
    }

    #[tokio::test]
    async fn completed_error_response_retains_cache_for_resume() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let req_id = RequestId::Number(3);
        worker.register_resource(ResourceKey::McpRequestId(req_id.clone()), http_request_id);

        worker
            .handle_server_message(ServerJsonRpcMessage::error(
                ErrorData::internal_error("boom", None),
                Some(req_id.clone()),
            ))
            .await
            .unwrap();

        let initial_events = drain_receiver(receiver).await;
        assert_eq!(initial_events.len(), 2);

        let resumed = worker
            .resume(EventId {
                http_request_id: Some(http_request_id),
                index: 0,
            })
            .await
            .unwrap();
        let replayed = drain_receiver(resumed).await;
        assert!(
            replayed.iter().any(|ev| {
                ev.event_id.as_deref() == Some("1/0")
                    && matches!(
                        ev.message.as_deref(),
                        Some(ServerJsonRpcMessage::Error(err)) if err.id.as_ref() == Some(&req_id)
                    )
            }),
            "expected error response 1/0 to be replayed on resume, got: {replayed:?}"
        );
    }

    #[tokio::test]
    async fn resume_after_close_sse_stream_replays_completed_response() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let req_id = RequestId::Number(4);
        worker.register_resource(ResourceKey::McpRequestId(req_id.clone()), http_request_id);

        worker
            .close_sse_stream(Some(http_request_id), Some(Duration::from_millis(50)))
            .await
            .unwrap();
        let disconnected = drain_receiver(receiver).await;
        assert_eq!(disconnected.len(), 2);
        assert_eq!(disconnected[0].event_id.as_deref(), Some("0/0"));
        assert_eq!(disconnected[1].event_id.as_deref(), Some("1/0"));

        worker
            .handle_server_message(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id.clone(),
            ))
            .await
            .unwrap();

        let resumed = worker
            .resume(EventId {
                http_request_id: Some(http_request_id),
                index: 1,
            })
            .await
            .unwrap();
        let replayed = drain_receiver(resumed).await;
        assert!(
            replayed.iter().any(|ev| {
                ev.event_id.as_deref() == Some("2/0")
                    && matches!(
                        ev.message.as_deref(),
                        Some(ServerJsonRpcMessage::Response(resp)) if resp.id == req_id
                    )
            }),
            "expected response 2/0 to be replayed after close_sse_stream, got: {replayed:?}"
        );
    }

    #[tokio::test]
    async fn resume_evicts_expired_completed_channel_without_other_events() {
        let config = SessionConfig {
            completed_cache_ttl: Duration::ZERO,
            ..SessionConfig::default()
        };
        let (_handle, mut worker) = create_local_session("test-session", config);
        let _receiver = worker.establish_request_wise_channel().await.unwrap();
        let req_id = RequestId::Number(5);
        worker.register_resource(ResourceKey::McpRequestId(req_id.clone()), 0);

        worker
            .handle_server_message(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id,
            ))
            .await
            .unwrap();

        let err = worker
            .resume(EventId {
                http_request_id: Some(0),
                index: 0,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, SessionError::ChannelClosed(Some(0))));
        assert!(worker.tx_router.is_empty());
    }

    struct DropDetector(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropDetector {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[derive(Clone)]
    #[allow(dead_code)]
    struct DropFlag(Arc<DropDetector>);

    async fn spawn_initialized_session(
        config: SessionConfig,
    ) -> (LocalSessionHandle, WorkerTransport<LocalSessionWorker>) {
        use crate::{
            model::{
                ClientCapabilities, Implementation, InitializeRequest, InitializeRequestParams,
                InitializeResult, ProtocolVersion, ServerCapabilities,
            },
            transport::Transport,
        };

        let (handle, worker) = create_local_session("test-session", config);
        let mut transport = WorkerTransport::spawn(worker);
        let init_handle = tokio::spawn({
            let handle = handle.clone();
            async move {
                let init_req = ClientJsonRpcMessage::request(
                    ClientRequest::InitializeRequest(InitializeRequest::new(
                        InitializeRequestParams::new(
                            ClientCapabilities::default(),
                            Implementation::new("test", "1.0"),
                        ),
                    )),
                    RequestId::Number(1),
                );
                handle.initialize(init_req).await
            }
        });
        let received = transport.receive().await.expect("initialize forwarded");
        assert!(matches!(received, ClientJsonRpcMessage::Request(_)));
        transport
            .send(ServerJsonRpcMessage::response(
                crate::model::ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default())
                        .with_protocol_version(ProtocolVersion::default()),
                ),
                RequestId::Number(1),
            ))
            .await
            .unwrap();
        init_handle.await.unwrap().unwrap();
        (handle, transport)
    }

    async fn start_ping_request(
        handle: &LocalSessionHandle,
        transport: &mut WorkerTransport<LocalSessionWorker>,
        request_id: RequestId,
    ) -> StreamableHttpMessageReceiver {
        use crate::{model::PingRequest, transport::Transport};

        let receiver = handle.establish_request_wise_channel().await.unwrap();
        handle
            .push_message(
                ClientJsonRpcMessage::request(
                    ClientRequest::PingRequest(PingRequest::default()),
                    request_id,
                ),
                receiver.http_request_id,
            )
            .await
            .unwrap();
        assert!(transport.receive().await.is_some());
        receiver
    }

    async fn advance(duration: Duration) {
        tokio::time::advance(duration).await;
        tokio::task::yield_now().await;
    }

    /// A disconnect whose priming event is blocked on a full stream that the client does not
    /// read must not hold up a close of the session.
    #[tokio::test(start_paused = true)]
    async fn close_does_not_wait_for_a_disconnect_blocked_on_a_full_stream() {
        const RETRY: Duration = Duration::from_millis(50);
        let config = SessionConfig {
            channel_capacity: 1,
            keep_alive: None,
            sse_retry: Some(RETRY),
            ..SessionConfig::default()
        };
        let (handle, mut transport) = spawn_initialized_session(config).await;
        // The stream's own priming event fills its one slot; the client does not read it.
        let mut receiver = start_ping_request(&handle, &mut transport, RequestId::Number(2)).await;
        let http_request_id = receiver.http_request_id.unwrap();

        let disconnect = tokio::spawn({
            let handle = handle.clone();
            async move { handle.close_sse_stream(http_request_id, Some(RETRY)).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !disconnect.is_finished(),
            "the disconnect should be blocked on the full stream"
        );

        tokio::time::timeout(Duration::from_secs(5), handle.close())
            .await
            .expect("close must not wait for the blocked disconnect")
            .unwrap();

        assert!(disconnect.await.unwrap().is_err());
        assert!(receiver.inner.recv().await.is_some());
        assert!(
            receiver.inner.recv().await.is_none(),
            "the stream ends after the close, without the disconnect's priming event"
        );
    }

    /// A stream that the client does not read must not stop the session from taking the
    /// client's next request.
    #[tokio::test(start_paused = true)]
    async fn unread_stream_does_not_block_other_requests() {
        use crate::{
            model::{ServerNotification, ToolListChangedNotification},
            transport::Transport,
        };

        let config = SessionConfig {
            channel_capacity: 1,
            keep_alive: None,
            sse_retry: None,
            ..SessionConfig::default()
        };
        let (handle, mut transport) = spawn_initialized_session(config).await;
        let _unread = handle.establish_common_channel().await.unwrap();
        // The first notification fills the stream's one slot. The second has nowhere to go.
        for _ in 0..2 {
            let send = transport.send(ServerJsonRpcMessage::notification(
                ServerNotification::ToolListChangedNotification(
                    ToolListChangedNotification::default(),
                ),
            ));
            tokio::spawn(send);
        }
        advance(Duration::from_millis(100)).await;

        tokio::time::timeout(
            Duration::from_secs(5),
            start_ping_request(&handle, &mut transport, RequestId::Number(2)),
        )
        .await
        .expect("a request on another stream must still reach the service");
    }

    /// The final response of a request that waits for room on a full stream still goes out on
    /// that stream, ahead of the stream ending.
    #[tokio::test(start_paused = true)]
    async fn final_response_queued_behind_a_full_stream_is_delivered_on_it() {
        use crate::{
            model::{EmptyResult, ServerResult},
            transport::Transport,
        };

        let config = SessionConfig {
            channel_capacity: 1,
            keep_alive: None,
            sse_retry: Some(Duration::from_millis(50)),
            ..SessionConfig::default()
        };
        let (handle, mut transport) = spawn_initialized_session(config).await;
        // The priming event fills the one slot of the stream, and the client does not read it.
        let mut receiver = start_ping_request(&handle, &mut transport, RequestId::Number(2)).await;
        let response = tokio::spawn(transport.send(ServerJsonRpcMessage::response(
            ServerResult::EmptyResult(EmptyResult {}),
            RequestId::Number(2),
        )));
        advance(Duration::from_millis(100)).await;

        assert_eq!(
            receiver.inner.recv().await.unwrap().event_id.unwrap(),
            "0/0"
        );
        let delivered = receiver.inner.recv().await;
        assert_eq!(
            delivered
                .expect("the response goes out on the stream")
                .event_id
                .unwrap(),
            "1/0"
        );
        assert!(receiver.inner.recv().await.is_none());
        response.await.unwrap().unwrap();
    }

    /// Ending a stream without a priming event does not wait for the client to read it.
    #[tokio::test(start_paused = true)]
    async fn close_sse_stream_without_priming_does_not_wait_for_room() {
        let config = SessionConfig {
            channel_capacity: 1,
            keep_alive: None,
            sse_retry: Some(Duration::from_millis(50)),
            ..SessionConfig::default()
        };
        let (handle, mut transport) = spawn_initialized_session(config).await;
        let mut receiver = start_ping_request(&handle, &mut transport, RequestId::Number(2)).await;
        let http_request_id = receiver.http_request_id.unwrap();

        tokio::time::timeout(
            Duration::from_secs(5),
            handle.close_sse_stream(http_request_id, None),
        )
        .await
        .expect("the stream ends at once")
        .unwrap();
        assert!(receiver.inner.recv().await.is_some());
        assert!(receiver.inner.recv().await.is_none());
    }

    const KEEP_ALIVE: Duration = Duration::from_secs(10);

    fn keep_alive_config() -> SessionConfig {
        SessionConfig {
            keep_alive: Some(KEEP_ALIVE),
            sse_retry: None,
            ..SessionConfig::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_should_not_close_session_when_client_awaits_request() {
        use crate::transport::Transport;

        let (handle, mut transport) = spawn_initialized_session(keep_alive_config()).await;
        let req_id = RequestId::Number(2);
        let receiver = start_ping_request(&handle, &mut transport, req_id.clone()).await;

        advance(KEEP_ALIVE * 3).await;
        transport
            .send(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id,
            ))
            .await
            .unwrap();

        assert_eq!(drain_receiver(receiver).await.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_should_close_session_when_client_abandons_request() {
        let (handle, mut transport) = spawn_initialized_session(keep_alive_config()).await;
        let receiver = start_ping_request(&handle, &mut transport, RequestId::Number(2)).await;

        drop(receiver);
        advance(KEEP_ALIVE).await;

        assert!(handle.event_tx.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_should_not_close_session_when_client_holds_standalone_stream() {
        let (handle, _transport) = spawn_initialized_session(keep_alive_config()).await;
        let _receiver = handle.establish_common_channel().await.unwrap();

        advance(KEEP_ALIVE * 3).await;

        assert!(!handle.event_tx.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_should_not_close_session_when_client_holds_shadow_stream() {
        let (handle, _transport) = spawn_initialized_session(keep_alive_config()).await;
        let primary = handle.establish_common_channel().await.unwrap();
        let _shadow = handle.establish_common_channel().await.unwrap();

        drop(primary);
        advance(KEEP_ALIVE * 3).await;

        assert!(!handle.event_tx.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_should_close_session_when_client_drops_standalone_stream() {
        let (handle, _transport) = spawn_initialized_session(keep_alive_config()).await;
        let receiver = handle.establish_common_channel().await.unwrap();

        drop(receiver);
        advance(KEEP_ALIVE).await;

        assert!(handle.event_tx.is_closed());
    }

    async fn spawn_session_idle_since_response()
    -> (LocalSessionHandle, WorkerTransport<LocalSessionWorker>) {
        use crate::transport::Transport;

        let (handle, mut transport) = spawn_initialized_session(keep_alive_config()).await;
        let req_id = RequestId::Number(2);
        let receiver = start_ping_request(&handle, &mut transport, req_id.clone()).await;
        advance(KEEP_ALIVE * 3 / 2).await;
        transport
            .send(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id,
            ))
            .await
            .unwrap();
        drain_receiver(receiver).await;
        (handle, transport)
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_should_restart_when_awaited_request_completes() {
        let (handle, _transport) = spawn_session_idle_since_response().await;

        advance(KEEP_ALIVE - Duration::from_millis(1)).await;

        assert!(!handle.event_tx.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_should_close_session_after_awaited_request_completes() {
        let (handle, _transport) = spawn_session_idle_since_response().await;

        advance(KEEP_ALIVE).await;

        assert!(handle.event_tx.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn idle_session_evicts_completed_cache_at_ttl_without_keep_alive() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::{
            model::{PingRequest, ServerRequest},
            service::OriginatingRequestId,
            transport::Transport,
        };

        let config = SessionConfig {
            keep_alive: None,
            completed_cache_ttl: Duration::from_secs(60),
            ..SessionConfig::default()
        };
        let (handle, mut transport) = spawn_initialized_session(config).await;

        let receiver = handle.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let req_id = RequestId::Number(2);
        handle
            .push_message(
                ClientJsonRpcMessage::request(
                    ClientRequest::PingRequest(PingRequest::default()),
                    req_id.clone(),
                ),
                Some(http_request_id),
            )
            .await
            .unwrap();
        assert!(transport.receive().await.is_some());

        let dropped = Arc::new(AtomicBool::new(false));
        #[expect(
            deprecated,
            reason = "roots is SEP-2577-deprecated; any restricted request works here"
        )]
        let mut associated = crate::model::ListRootsRequest {
            method: Default::default(),
            extensions: Default::default(),
        };
        associated
            .extensions
            .insert(OriginatingRequestId(req_id.clone()));
        associated
            .extensions
            .insert(DropFlag(Arc::new(DropDetector(dropped.clone()))));
        transport
            .send(ServerJsonRpcMessage::request(
                ServerRequest::ListRootsRequest(associated),
                RequestId::Number(100),
            ))
            .await
            .unwrap();

        transport
            .send(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id,
            ))
            .await
            .unwrap();

        let events = drain_receiver(receiver).await;
        assert_eq!(events.len(), 3);
        drop(events);
        assert!(!dropped.load(Ordering::SeqCst));

        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::task::yield_now().await;
        assert!(!dropped.load(Ordering::SeqCst));

        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(
            dropped.load(Ordering::SeqCst),
            "completed cache must be evicted at TTL even when idle without keep_alive"
        );

        let err = handle
            .resume(EventId {
                http_request_id: Some(http_request_id),
                index: 0,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, SessionError::ChannelClosed(Some(id)) if id == http_request_id));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_cache_eviction_does_not_extend_keep_alive_timeout() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::{
            model::{PingRequest, ServerRequest},
            service::OriginatingRequestId,
            transport::Transport,
        };

        let config = SessionConfig {
            keep_alive: Some(Duration::from_secs(100)),
            completed_cache_ttl: Duration::from_secs(60),
            ..SessionConfig::default()
        };
        let (handle, mut transport) = spawn_initialized_session(config).await;

        let receiver = handle.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let req_id = RequestId::Number(2);
        handle
            .push_message(
                ClientJsonRpcMessage::request(
                    ClientRequest::PingRequest(PingRequest::default()),
                    req_id.clone(),
                ),
                Some(http_request_id),
            )
            .await
            .unwrap();
        assert!(transport.receive().await.is_some());

        let dropped = Arc::new(AtomicBool::new(false));
        #[expect(
            deprecated,
            reason = "roots is SEP-2577-deprecated; any restricted request works here"
        )]
        let mut associated = crate::model::ListRootsRequest {
            method: Default::default(),
            extensions: Default::default(),
        };
        associated
            .extensions
            .insert(OriginatingRequestId(req_id.clone()));
        associated
            .extensions
            .insert(DropFlag(Arc::new(DropDetector(dropped.clone()))));
        transport
            .send(ServerJsonRpcMessage::request(
                ServerRequest::ListRootsRequest(associated),
                RequestId::Number(100),
            ))
            .await
            .unwrap();

        transport
            .send(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                req_id,
            ))
            .await
            .unwrap();

        let events = drain_receiver(receiver).await;
        assert_eq!(events.len(), 3);
        drop(events);
        assert!(!dropped.load(Ordering::SeqCst));

        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert!(
            dropped.load(Ordering::SeqCst),
            "completed cache must be evicted at TTL"
        );

        tokio::time::advance(Duration::from_secs(40)).await;
        tokio::task::yield_now().await;
        assert!(
            transport.receive().await.is_none(),
            "idle keep_alive timeout must not be extended by cache eviction wakeup"
        );
        drop(handle);
    }
}

#[cfg(test)]
mod resume_replay_tests {
    use super::*;
    use crate::model::{
        EmptyResult, NumberOrString, ProgressNotification, ServerResult,
        ToolListChangedNotification,
    };

    /// Takes what a resume has replayed. `sync` sends before `resume` returns,
    /// so nothing is still on its way when this runs.
    fn replayed_ids(receiver: &mut StreamableHttpMessageReceiver) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(event) = receiver.inner.try_recv() {
            ids.push(event.event_id.expect("cached events carry an id"));
        }
        ids
    }

    fn progress(token: &ProgressToken, progress: f64) -> ServerJsonRpcMessage {
        ServerJsonRpcMessage::notification(
            ProgressNotification::new(ProgressNotificationParam::new(token.clone(), progress))
                .into(),
        )
    }

    fn tool_list_changed() -> ServerJsonRpcMessage {
        ServerJsonRpcMessage::notification(ToolListChangedNotification::default().into())
    }

    #[tokio::test]
    async fn request_wise_resume_replays_only_events_after_last_event_id() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let mut receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let token = ProgressToken(NumberOrString::Number(9));
        worker.register_resource(ResourceKey::ProgressToken(token.clone()), http_request_id);

        worker
            .handle_server_message(progress(&token, 1.0))
            .await
            .unwrap();
        worker
            .handle_server_message(progress(&token, 2.0))
            .await
            .unwrap();
        // The priming event, then the two progress notifications.
        assert_eq!(replayed_ids(&mut receiver), ["0/0", "1/0", "2/0"]);
        drop(receiver);

        // The client read up to the first progress notification.
        let mut resumed = worker.resume("1/0".parse().unwrap()).await.unwrap();
        assert_eq!(replayed_ids(&mut resumed), ["2/0"]);
        drop(resumed);

        // The client read everything: there is nothing to replay.
        let mut resumed = worker.resume("2/0".parse().unwrap()).await.unwrap();
        assert!(replayed_ids(&mut resumed).is_empty());
        drop(resumed);

        // The client read only the priming event.
        let mut resumed = worker.resume("0/0".parse().unwrap()).await.unwrap();
        assert_eq!(replayed_ids(&mut resumed), ["1/0", "2/0"]);
    }

    #[tokio::test]
    async fn request_wise_resume_rejects_an_event_id_that_was_never_sent() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let receiver = worker.establish_request_wise_channel().await.unwrap();
        drop(receiver);

        // Only the priming event `0/0` exists.
        let result = worker.resume("1/0".parse().unwrap()).await;
        assert!(matches!(result, Err(SessionError::InvalidEventId)));
    }

    #[tokio::test]
    async fn common_resume_replays_only_events_after_last_event_id() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        let mut receiver = worker.establish_common_channel().await.unwrap();
        worker
            .handle_server_message(tool_list_changed())
            .await
            .unwrap();
        worker
            .handle_server_message(tool_list_changed())
            .await
            .unwrap();
        let sent = replayed_ids(&mut receiver);
        assert_eq!(sent.len(), 2);
        // `0` is the id of the priming event that opens a standalone stream.
        // An event must not share it, or `Last-Event-ID: 0` could not tell
        // "read the priming event only" from "read the first event".
        assert!(!sent.contains(&"0".to_owned()), "{sent:?}");
        drop(receiver);

        // The client read up to the first event.
        let mut resumed = worker.resume(sent[0].parse().unwrap()).await.unwrap();
        assert_eq!(replayed_ids(&mut resumed), [sent[1].as_str()]);
        drop(resumed);

        // The client read everything: there is nothing to replay.
        let mut resumed = worker.resume(sent[1].parse().unwrap()).await.unwrap();
        assert!(replayed_ids(&mut resumed).is_empty());
        drop(resumed);

        // The client read only the priming event.
        let mut resumed = worker.resume("0".parse().unwrap()).await.unwrap();
        assert_eq!(replayed_ids(&mut resumed), sent);
    }

    #[tokio::test]
    async fn new_standalone_stream_replays_every_cached_event() {
        let (_handle, mut worker) = create_local_session("test-session", SessionConfig::default());
        // Sent before any standalone stream is open: cached for the first one.
        worker
            .handle_server_message(tool_list_changed())
            .await
            .unwrap();
        worker
            .handle_server_message(tool_list_changed())
            .await
            .unwrap();

        let mut receiver = worker.establish_common_channel().await.unwrap();
        assert_eq!(replayed_ids(&mut receiver).len(), 2);
    }

    /// Counts the sends that have gone out, and forgets them.
    fn take_delivered(deliveries: &mut Vec<Delivery>) -> usize {
        let before = deliveries.len();
        deliveries.retain_mut(|delivery| match delivery.try_recv() {
            Ok(result) => {
                result.unwrap();
                false
            }
            Err(oneshot::error::TryRecvError::Empty) => true,
            Err(oneshot::error::TryRecvError::Closed) => panic!("a send was dropped"),
        });
        before - deliveries.len()
    }

    fn small_stream_config() -> SessionConfig {
        SessionConfig {
            channel_capacity: 2,
            keep_alive: None,
            sse_retry: None,
            ..SessionConfig::default()
        }
    }

    #[tokio::test]
    async fn messages_for_a_full_stream_wait_and_go_out_in_order() {
        let (_handle, mut worker) = create_local_session("test-session", small_stream_config());
        let mut receiver = worker.establish_common_channel().await.unwrap();
        let mut deliveries = Vec::new();
        for _ in 0..5 {
            deliveries.push(
                worker
                    .handle_server_message(tool_list_changed())
                    .await
                    .unwrap(),
            );
        }
        // Two fit in the stream. The other three wait, and their senders with them.
        assert_eq!(take_delivered(&mut deliveries), 2);

        let mut read = Vec::new();
        for expected_delivered in [1, 1, 1] {
            read.push(receiver.inner.recv().await.unwrap().event_id.unwrap());
            worker.flush(StreamKey::Common).await;
            assert_eq!(take_delivered(&mut deliveries), expected_delivered);
        }
        while let Ok(event) = receiver.inner.try_recv() {
            read.push(event.event_id.unwrap());
        }
        assert_eq!(read, ["1", "2", "3", "4", "5"]);
        assert!(deliveries.is_empty());
    }

    #[tokio::test]
    async fn resume_with_messages_waiting_sends_each_message_once() {
        let (_handle, mut worker) = create_local_session("test-session", small_stream_config());
        let stalled = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = stalled.http_request_id.unwrap();
        let token = ProgressToken(NumberOrString::Number(9));
        worker.register_resource(ResourceKey::ProgressToken(token.clone()), http_request_id);
        let mut deliveries = Vec::new();
        for n in 0..4 {
            deliveries.push(
                worker
                    .handle_server_message(progress(&token, n as f64))
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(take_delivered(&mut deliveries), 2);

        // The client read the first event, then its connection went quiet and it came back.
        // The replay takes one of the two places of the new stream, so one waiting message
        // goes out behind it.
        let mut resumed = worker.resume("0/0".parse().unwrap()).await.unwrap();
        worker.flush(StreamKey::Request(http_request_id)).await;
        assert_eq!(take_delivered(&mut deliveries), 1);
        let mut read = replayed_ids(&mut resumed);
        assert_eq!(read, ["1/0", "2/0"]);
        worker.flush(StreamKey::Request(http_request_id)).await;
        assert_eq!(take_delivered(&mut deliveries), 1);
        read.extend(replayed_ids(&mut resumed));
        assert_eq!(read, ["1/0", "2/0", "3/0"]);
    }

    /// Keeps every stored event and numbers it in the order it arrived.
    #[derive(Default)]
    struct RecordingStore(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl EventStore for RecordingStore {
        async fn store_event(
            &self,
            _stream_id: &str,
            _event: &ServerSseMessage,
        ) -> Result<String, EventStoreError> {
            let mut ids = self.0.lock().unwrap();
            let id = format!("stored-{}", ids.len());
            ids.push(id.clone());
            Ok(id)
        }

        async fn replay_events_after(
            &self,
            _last_event_id: &str,
        ) -> Result<crate::transport::streamable_http_server::session::EventStream, EventStoreError>
        {
            Err("not used".into())
        }
    }

    #[tokio::test]
    async fn messages_waiting_for_a_full_stream_are_already_stored() {
        let store = Arc::new(RecordingStore::default());
        let config = SessionConfig {
            channel_capacity: 1,
            ..small_stream_config()
        };
        let (_handle, mut worker) =
            create_local_session_with_event_store("test-session", config, Some(store.clone()));
        let mut receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let token = ProgressToken(NumberOrString::Number(9));
        worker.register_resource(ResourceKey::ProgressToken(token.clone()), http_request_id);
        let request_id = RequestId::Number(2);
        worker.register_resource(
            ResourceKey::McpRequestId(request_id.clone()),
            http_request_id,
        );
        let response =
            ServerJsonRpcMessage::response(ServerResult::EmptyResult(EmptyResult {}), request_id);

        let mut deliveries = Vec::new();
        for message in [progress(&token, 1.0), progress(&token, 2.0), response] {
            deliveries.push(worker.handle_server_message(message).await.unwrap());
        }
        // One fits in the stream. All three are stored, so a client that reconnects through
        // the event store gets the response even if it never reads this stream again.
        assert_eq!(take_delivered(&mut deliveries), 1);
        assert_eq!(
            *store.0.lock().unwrap(),
            ["stored-0", "stored-1", "stored-2"]
        );

        let mut read = Vec::new();
        for _ in 0..3 {
            read.push(receiver.inner.recv().await.unwrap().event_id.unwrap());
            worker.flush(StreamKey::Request(http_request_id)).await;
        }
        // Delivery sends the stored event and does not store it again.
        assert_eq!(read, ["stored-0", "stored-1", "stored-2"]);
        assert_eq!(*store.0.lock().unwrap(), read);
    }

    #[tokio::test]
    async fn final_response_waits_for_a_full_stream_and_then_completes() {
        let config = SessionConfig {
            channel_capacity: 1,
            ..small_stream_config()
        };
        let (_handle, mut worker) = create_local_session("test-session", config);
        let mut receiver = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = receiver.http_request_id.unwrap();
        let token = ProgressToken(NumberOrString::Number(9));
        worker.register_resource(ResourceKey::ProgressToken(token.clone()), http_request_id);
        let request_id = RequestId::Number(2);
        worker.register_resource(
            ResourceKey::McpRequestId(request_id.clone()),
            http_request_id,
        );

        let mut deliveries = vec![
            worker
                .handle_server_message(progress(&token, 1.0))
                .await
                .unwrap(),
            worker
                .handle_server_message(ServerJsonRpcMessage::response(
                    ServerResult::EmptyResult(EmptyResult {}),
                    request_id,
                ))
                .await
                .unwrap(),
        ];
        assert_eq!(take_delivered(&mut deliveries), 1);
        assert!(worker.tx_router[&http_request_id].completed_at.is_none());

        assert_eq!(
            receiver.inner.recv().await.unwrap().event_id.unwrap(),
            "0/0"
        );
        worker.flush(StreamKey::Request(http_request_id)).await;
        assert_eq!(take_delivered(&mut deliveries), 1);
        assert!(worker.tx_router[&http_request_id].completed_at.is_some());
        assert_eq!(
            receiver.inner.recv().await.unwrap().event_id.unwrap(),
            "1/0"
        );
        assert!(
            receiver.inner.recv().await.is_none(),
            "the stream ends after the response"
        );
    }

    /// A final response can complete its request long after the client has started another one
    /// with the same progress token. The token then belongs to the newer request.
    #[tokio::test]
    async fn delayed_completion_keeps_a_progress_token_a_newer_request_registered() {
        let config = SessionConfig {
            channel_capacity: 1,
            ..small_stream_config()
        };
        let (_handle, mut worker) = create_local_session("test-session", config);
        let token = ProgressToken(NumberOrString::Number(9));
        let token_key = ResourceKey::ProgressToken(token.clone());

        let mut old = worker.establish_request_wise_channel().await.unwrap();
        let old_id = old.http_request_id.unwrap();
        let old_request = RequestId::Number(2);
        let old_request_key = ResourceKey::McpRequestId(old_request.clone());
        worker.register_resource(old_request_key.clone(), old_id);
        worker.register_resource(token_key.clone(), old_id);
        // The progress notification fills the stream, so the final response waits behind it.
        worker
            .handle_server_message(progress(&token, 1.0))
            .await
            .unwrap();
        worker
            .handle_server_message(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                old_request,
            ))
            .await
            .unwrap();
        assert!(worker.tx_router[&old_id].completed_at.is_none());

        let mut new = worker.establish_request_wise_channel().await.unwrap();
        let new_id = new.http_request_id.unwrap();
        worker.register_resource(ResourceKey::McpRequestId(RequestId::Number(3)), new_id);
        worker.register_resource(token_key.clone(), new_id);

        assert_eq!(replayed_ids(&mut old), ["0/0"]);
        worker.flush(StreamKey::Request(old_id)).await;
        assert!(worker.tx_router[&old_id].completed_at.is_some());
        assert!(!worker.resource_router.contains_key(&old_request_key));

        assert_eq!(worker.resource_router.get(&token_key), Some(&new_id));
        worker
            .handle_server_message(progress(&token, 2.0))
            .await
            .unwrap();
        assert_eq!(replayed_ids(&mut new), ["0/1"]);
    }

    /// Closing a request's channel by hand drops the final response queued on it, and with it
    /// the step that would have removed the request's routes.
    #[tokio::test]
    async fn manual_close_with_a_queued_final_response_removes_its_routes() {
        let config = SessionConfig {
            channel_capacity: 1,
            ..small_stream_config()
        };
        let (_handle, mut worker) = create_local_session("test-session", config);
        let unread = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = unread.http_request_id.unwrap();
        let token = ProgressToken(NumberOrString::Number(9));
        worker.register_resource(ResourceKey::ProgressToken(token.clone()), http_request_id);
        let request_id = RequestId::Number(2);
        worker.register_resource(
            ResourceKey::McpRequestId(request_id.clone()),
            http_request_id,
        );
        worker
            .handle_server_message(progress(&token, 1.0))
            .await
            .unwrap();
        let mut response = worker
            .handle_server_message(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                request_id,
            ))
            .await
            .unwrap();
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        worker.close_request_wise_channel(http_request_id);
        assert!(
            worker.resource_router.is_empty(),
            "routes left behind: {:?}",
            worker.resource_router
        );
        // The sender of the response learns that it did not go out.
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    /// A response that is sent only after its channel was closed by hand has no stream to go
    /// to. Its sender is told, and it does not end up on the standalone stream.
    #[tokio::test]
    async fn response_sent_after_a_manual_close_fails_instead_of_going_to_the_common_stream() {
        let config = SessionConfig {
            channel_capacity: 1,
            ..small_stream_config()
        };
        let (_handle, mut worker) = create_local_session("test-session", config);
        let mut common = worker.establish_common_channel().await.unwrap();
        let unread = worker.establish_request_wise_channel().await.unwrap();
        let http_request_id = unread.http_request_id.unwrap();
        let token = ProgressToken(NumberOrString::Number(9));
        worker.register_resource(ResourceKey::ProgressToken(token.clone()), http_request_id);
        let request_id = RequestId::Number(2);
        worker.register_resource(
            ResourceKey::McpRequestId(request_id.clone()),
            http_request_id,
        );
        // Something is queued when the channel closes, but not the final response.
        for n in 0..2 {
            worker
                .handle_server_message(progress(&token, n as f64))
                .await
                .unwrap();
        }
        assert_eq!(worker.tx_router[&http_request_id].tx.pending.len(), 1);

        worker.close_request_wise_channel(http_request_id);
        let result = worker
            .handle_server_message(ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                request_id,
            ))
            .await;
        assert!(
            matches!(result, Err(SessionError::ChannelClosed(Some(id))) if id == http_request_id),
            "{result:?}"
        );
        assert!(replayed_ids(&mut common).is_empty());
    }

    /// A client can reconnect while a disconnect still waits behind a full stream. The
    /// disconnect was meant for the connection that the client has left, so it must not end
    /// the new one.
    #[tokio::test]
    async fn resume_with_a_disconnect_waiting_keeps_the_new_stream_open() {
        for retry in [Some(Duration::from_millis(50)), None] {
            let (_handle, mut worker) = create_local_session("test-session", small_stream_config());
            // Not read, and not dropped: a dropped stream would take the disconnect at once.
            let stalled = worker.establish_request_wise_channel().await.unwrap();
            let http_request_id = stalled.http_request_id.unwrap();
            let token = ProgressToken(NumberOrString::Number(9));
            worker.register_resource(ResourceKey::ProgressToken(token.clone()), http_request_id);
            let request_id = RequestId::Number(2);
            worker.register_resource(
                ResourceKey::McpRequestId(request_id.clone()),
                http_request_id,
            );

            // Two fit in the stream. One waits ahead of the disconnect, two behind it.
            let mut deliveries = Vec::new();
            for n in 0..3 {
                let message = progress(&token, n as f64);
                deliveries.push(worker.handle_server_message(message).await.unwrap());
            }
            let mut disconnect = worker
                .close_sse_stream(Some(http_request_id), retry)
                .await
                .unwrap();
            let response = ServerJsonRpcMessage::response(
                ServerResult::EmptyResult(EmptyResult {}),
                request_id,
            );
            for message in [progress(&token, 3.0), response] {
                deliveries.push(worker.handle_server_message(message).await.unwrap());
            }
            assert_eq!(take_delivered(&mut deliveries), 2);
            assert!(matches!(
                disconnect.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));

            // The client read the first event before its connection went quiet.
            let mut resumed = worker.resume("0/0".parse().unwrap()).await.unwrap();
            let mut read = Vec::new();
            while let Some(event) = {
                worker.flush(StreamKey::Request(http_request_id)).await;
                resumed.inner.recv().await
            } {
                assert!(event.message.is_some(), "not a message: {event:?}");
                read.push(event.event_id.unwrap());
            }
            // Everything arrives once and in order, and the stream ends with the response.
            assert_eq!(read, ["1/0", "2/0", "3/0", "4/0"]);
            assert_eq!(take_delivered(&mut deliveries), 3);
            assert!(worker.tx_router[&http_request_id].completed_at.is_some());
            // The caller of the disconnect is answered: the stream it closed has ended.
            assert!(matches!(disconnect.try_recv(), Ok(Ok(()))));
        }
    }

    /// The same for the standalone stream, where a disconnect ends the shadow streams too.
    #[tokio::test]
    async fn standalone_resume_with_a_disconnect_waiting_keeps_the_new_stream_open() {
        let (_handle, mut worker) = create_local_session("test-session", small_stream_config());
        let stalled = worker.establish_common_channel().await.unwrap();
        let mut shadow = worker.establish_common_channel().await.unwrap();
        let mut deliveries = Vec::new();
        for _ in 0..3 {
            let message = tool_list_changed();
            deliveries.push(worker.handle_server_message(message).await.unwrap());
        }
        let mut disconnect = worker
            .close_sse_stream(None, Some(Duration::from_millis(50)))
            .await
            .unwrap();
        deliveries.push(
            worker
                .handle_server_message(tool_list_changed())
                .await
                .unwrap(),
        );
        assert_eq!(take_delivered(&mut deliveries), 2);

        // The client's new connection is handled before the room its old one left.
        drop(stalled);
        let mut resumed = worker.resume("1".parse().unwrap()).await.unwrap();
        let mut read = Vec::new();
        for _ in 0..3 {
            worker.flush(StreamKey::Common).await;
            read.extend(replayed_ids(&mut resumed));
        }
        assert_eq!(read, ["2", "3", "4"]);
        assert!(matches!(
            resumed.inner.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(take_delivered(&mut deliveries), 2);
        assert!(matches!(disconnect.try_recv(), Ok(Ok(()))));
        assert!(matches!(
            shadow.inner.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }
}
