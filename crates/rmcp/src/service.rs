use std::{borrow::Cow, sync::OnceLock};

use futures::FutureExt;
#[cfg(not(feature = "local"))]
use futures::future::BoxFuture;
#[cfg(feature = "local")]
use futures::future::LocalBoxFuture;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Conditional Send helpers
//
// `MaybeSend`       – supertrait alias: `Send + Sync` without `local`, empty with `local`
// `MaybeSendFuture` – future bound alias: `Send` without `local`, empty with `local`
// `MaybeBoxFuture`  – boxed future type: `BoxFuture` without `local`, `LocalBoxFuture` with `local`
// ---------------------------------------------------------------------------

#[cfg(not(feature = "local"))]
#[doc(hidden)]
pub trait MaybeSend: Send + Sync {}
#[cfg(not(feature = "local"))]
impl<T: Send + Sync> MaybeSend for T {}

#[cfg(feature = "local")]
#[doc(hidden)]
pub trait MaybeSend {}
#[cfg(feature = "local")]
impl<T> MaybeSend for T {}

#[cfg(not(feature = "local"))]
#[doc(hidden)]
pub trait MaybeSendFuture: Send {}
#[cfg(not(feature = "local"))]
impl<T: Send> MaybeSendFuture for T {}

#[cfg(feature = "local")]
#[doc(hidden)]
pub trait MaybeSendFuture {}
#[cfg(feature = "local")]
impl<T> MaybeSendFuture for T {}

#[cfg(not(feature = "local"))]
pub(crate) type MaybeBoxFuture<'a, T> = BoxFuture<'a, T>;
#[cfg(feature = "local")]
pub(crate) type MaybeBoxFuture<'a, T> = LocalBoxFuture<'a, T>;

#[cfg(feature = "server")]
use crate::model::ClientNotification;
#[cfg(feature = "server")]
use crate::model::ServerJsonRpcMessage;
#[cfg(feature = "client")]
use crate::model::ServerNotification;
use crate::{
    error::ErrorData as McpError,
    model::{
        CancelledNotification, CancelledNotificationParam, ClientCapabilities, Extensions,
        GetExtensions, GetMeta, Implementation, JsonRpcError, JsonRpcMessage, JsonRpcNotification,
        JsonRpcRequest, JsonRpcResponse, NotificationMetaObject, NumberOrString, ProgressToken,
        ProtocolVersion, RequestId, RequestMetaObject,
    },
    transport::{DynamicTransportError, IntoTransport, Transport},
};
#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
pub use client::*;
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
pub use server::*;
#[cfg(feature = "tower")]
mod tower;
use tokio_util::sync::{CancellationToken, DropGuard};
#[cfg(feature = "tower")]
pub use tower::*;
use tracing::{Instrument as _, instrument};
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ServiceError {
    #[error("Mcp error: {0}")]
    McpError(McpError),
    #[error("Transport send error: {0}")]
    TransportSend(#[source] DynamicTransportError),
    #[error("Transport closed")]
    TransportClosed,
    #[error("Unexpected response type")]
    UnexpectedResponse,
    /// A fallback `CustomResult` could not be decoded as the expected result.
    /// A result already decoded as a different known variant yields `UnexpectedResponse`.
    #[cfg(feature = "client")]
    #[error("invalid {method} result{}{path}: {source}", if path.is_empty() { "" } else { " at " })]
    ResponseDecode {
        method: &'static str,
        /// An empty path indicates an error at the result root.
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("subscription consumer lagged behind its {capacity}-message buffer")]
    SubscriptionLagged { capacity: usize },
    #[error("task cancelled for reason {}", reason.as_deref().unwrap_or("<unknown>"))]
    Cancelled { reason: Option<String> },
    #[error("request timeout after {}", crate::time::Iso8601Duration(*timeout))]
    Timeout { timeout: Duration },
    /// The peer kept returning `input_required` beyond the configured round cap.
    #[error("input_required did not complete within {max_rounds} MRTR rounds")]
    InputRequiredRoundsExceeded { max_rounds: usize },
    /// A `list_all_*` walk kept returning a cursor beyond the configured page cap.
    #[error("listing did not finish within {max_pages} pages")]
    ListPaginationExceeded { max_pages: usize },
    /// An incoming response exceeded the transport's configured line length limit.
    #[error(
        "Incoming response exceeded the maximum line length ({max_line_length} bytes); \
         raise it with AsyncRwTransport::with_max_line_length \
         (or TokioChildProcessBuilder::max_line_length for a child process)"
    )]
    ResponseTooLarge { max_line_length: usize },
}

impl ServiceError {
    /// The `WWW-Authenticate` challenge from the 401/403 the transport hit
    /// while sending a request, if that is why the request failed.
    ///
    /// This is the counterpart of `ClientInitializeError::auth_challenge` for
    /// requests made after initialization, for example when a token is revoked
    /// or expires during a session.
    #[cfg(feature = "transport-streamable-http-client")]
    pub fn auth_challenge(&self) -> Option<&str> {
        use crate::transport::streamable_http_client::{AuthRequiredError, InsufficientScopeError};

        let Self::TransportSend(error) = self else {
            return None;
        };
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error.error.as_ref());
        while let Some(current) = source {
            if let Some(auth_required) = current.downcast_ref::<AuthRequiredError>() {
                return Some(&auth_required.www_authenticate_header);
            }
            if let Some(insufficient_scope) = current.downcast_ref::<InsufficientScopeError>() {
                return Some(&insufficient_scope.www_authenticate_header);
            }
            source = current.source();
        }
        None
    }

    /// Returns whether the request failed because authorization is required.
    ///
    /// This covers both missing or expired local OAuth authorization and an HTTP
    /// authorization challenge from the MCP server.
    #[cfg(feature = "client")]
    pub fn is_authorization_required(&self) -> bool {
        match self {
            Self::TransportSend(error) => error.is_authorization_required(),
            _ => false,
        }
    }
}

trait TransferObject:
    std::fmt::Debug + Clone + serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static
{
}

impl<T> TransferObject for T where
    T: std::fmt::Debug
        + serde::Serialize
        + serde::de::DeserializeOwned
        + Send
        + Sync
        + 'static
        + Clone
{
}

#[allow(private_bounds, reason = "there's no the third implementation")]
pub trait ServiceRole: std::fmt::Debug + Send + Sync + 'static + Copy + Clone {
    type Req: TransferObject + GetMeta<Metadata = RequestMetaObject> + GetExtensions;
    type Resp: TransferObject;
    type Not: TryInto<CancelledNotification, Error = Self::Not>
        + From<CancelledNotification>
        + TransferObject;
    type PeerReq: TransferObject + GetMeta<Metadata = RequestMetaObject> + GetExtensions;
    type PeerResp: TransferObject;
    type PeerNot: TryInto<CancelledNotification, Error = Self::PeerNot>
        + From<CancelledNotification>
        + TransferObject
        + GetMeta<Metadata = NotificationMetaObject>
        + GetExtensions;
    type InitializeError;
    const IS_CLIENT: bool;
    type Info: TransferObject;
    type PeerInfo: TransferObject;
    #[doc(hidden)]
    fn peer_request_method(_peer_request: &Self::PeerReq) -> Option<&str> {
        None
    }
    #[doc(hidden)]
    fn peer_notification_method(_peer_notification: &Self::PeerNot) -> Option<&str> {
        None
    }
    #[doc(hidden)]
    fn configure_direct_peer(_peer: &Peer<Self>, _info: &Self::Info) {}
    #[doc(hidden)]
    fn peer_cancelled_params(_notification: &Self::PeerNot) -> Option<&CancelledNotificationParam> {
        None
    }
    #[doc(hidden)]
    fn peer_cancels_subscriptions(_peer: &Peer<Self>) -> bool {
        false
    }
    #[doc(hidden)]
    fn is_subscription_request(_request: &Self::Req) -> bool {
        false
    }
    /// The progress token of an outbound progress notification, including one
    /// built as a [`CustomNotification`](crate::model::CustomNotification). The
    /// serve loop uses it to find the peer request the notification reports on.
    #[doc(hidden)]
    fn outbound_progress_token(_notification: &Self::Not) -> Option<ProgressToken> {
        None
    }
    /// Invalidate any response cache affected by an inbound peer notification.
    ///
    /// The serve loop calls this for every notification *before* subscription
    /// routing, so cache invalidation still runs when a notification is
    /// delivered through a `listen` subscription channel rather than the
    /// [`Service::handle_notification`] callbacks.
    #[doc(hidden)]
    fn invalidate_response_cache(
        _peer: &Peer<Self>,
        _notification: &Self::PeerNot,
    ) -> impl Future<Output = ()> + MaybeSendFuture {
        async {}
    }

    /// Rejects outbound requests when the negotiated protocol forbids this role
    /// from sending any.
    #[doc(hidden)]
    fn enforce_outbound_request(_peer: &Peer<Self>) -> Result<(), ServiceError> {
        Ok(())
    }

    /// SEP-2260 says clients receiving a server-to-client request with no
    /// associated outbound request should reject it with invalid params. An
    /// error return is sent back to the peer instead of dispatching to the
    /// handler.
    #[doc(hidden)]
    fn enforce_peer_request_association(
        _peer_request: &Self::PeerReq,
        _peer_info: Option<&Self::PeerInfo>,
        _association: PeerRequestAssociation,
    ) -> Result<(), McpError> {
        Ok(())
    }

    /// Rejects malformed inbound peer requests (for example, `tools/call` with
    /// explicit `null` arguments) before dispatching to [`Service::handle_request`].
    #[doc(hidden)]
    fn validate_peer_request(_peer_request: &Self::PeerReq) -> Result<(), McpError> {
        Ok(())
    }
}

/// How an inbound peer request relates to this side's in-flight outbound
/// requests (SEP-2260).
///
/// SEP-2260 defines no wire field for association, so only stream-separating
/// transports (streamable HTTP) can observe it; other transports yield
/// [`Self::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "intentionally exhaustive")]
pub enum PeerRequestAssociation {
    /// Arrived on the response stream of an in-flight outbound request.
    Associated,
    /// Arrived on a stream tied to no in-flight outbound request (e.g. the
    /// streamable HTTP standalone GET stream).
    Unassociated,
    /// The transport cannot distinguish streams; only the coarse in-flight
    /// signal is available.
    Unknown { has_pending_outbound_request: bool },
}

pub(crate) fn uses_legacy_lifecycle(
    protocol_version: Option<&ProtocolVersion>,
    uses_discover_lifecycle: bool,
) -> bool {
    !uses_discover_lifecycle && protocol_version.is_none_or(ProtocolVersion::has_initialize)
}

pub(crate) fn peer_request_association<Req: crate::model::GetExtensions, V>(
    request: &Req,
    local_responder_pool: &std::collections::HashMap<RequestId, V>,
) -> PeerRequestAssociation {
    match request.extensions().get::<InboundStreamOrigin>() {
        None => PeerRequestAssociation::Unknown {
            has_pending_outbound_request: !local_responder_pool.is_empty(),
        },
        Some(InboundStreamOrigin::Unassociated) => PeerRequestAssociation::Unassociated,
        Some(InboundStreamOrigin::OutboundRequest(id)) => {
            if local_responder_pool.contains_key(id) {
                PeerRequestAssociation::Associated
            } else {
                PeerRequestAssociation::Unassociated
            }
        }
    }
}

tokio::task_local! {
    pub(crate) static ORIGINATING_REQUEST: RequestId;
    /// The protocol version the originating request names in its `_meta`.
    pub(crate) static ORIGINATING_PROTOCOL_VERSION: Option<ProtocolVersion>;
}

/// The protocol version named by the request the current handler is serving,
/// if any. Like [`ORIGINATING_REQUEST`], it does not cross `tokio::spawn`.
#[cfg(feature = "server")]
pub(crate) fn originating_protocol_version() -> Option<ProtocolVersion> {
    ORIGINATING_PROTOCOL_VERSION
        .try_with(Clone::clone)
        .ok()
        .flatten()
}

/// Marker in an outbound request's non-serialized [`Extensions`] identifying
/// the in-flight peer request it was issued from (SEP-2260). Attached for both
/// roles whenever a request is sent from within a request handler; the
/// streamable HTTP server reads it to deliver server-initiated requests on the
/// originating request's SSE stream. Never on the wire (SEP-2260 defines no
/// wire field), so session managers that serialize messages between processes
/// lose it and such requests fall back to the standalone stream with a warning.
/// The association is task-local and does not cross `tokio::spawn`, so use the
/// task manager for long-running work.
///
/// The client receive-side mirror is [`InboundStreamOrigin`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(clippy::exhaustive_structs, reason = "intentionally exhaustive")]
pub struct OriginatingRequestId(pub RequestId);

/// Marker in an inbound request's non-serialized [`Extensions`] recording
/// which HTTP response stream it arrived on: the receive-side mirror of
/// [`OriginatingRequestId`]. Never on the wire (SEP-2260 defines no wire
/// field); when absent, the coarse in-flight check applies.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "intentionally exhaustive")]
pub enum InboundStreamOrigin {
    /// The standalone GET stream, or a POST response stream not tied to an
    /// outbound request.
    Unassociated,
    /// The SSE response stream of the POST that carried this outbound request.
    OutboundRequest(RequestId),
}

pub type TxJsonRpcMessage<R> =
    JsonRpcMessage<<R as ServiceRole>::Req, <R as ServiceRole>::Resp, <R as ServiceRole>::Not>;
pub type RxJsonRpcMessage<R> = JsonRpcMessage<
    <R as ServiceRole>::PeerReq,
    <R as ServiceRole>::PeerResp,
    <R as ServiceRole>::PeerNot,
>;

#[cfg(not(feature = "local"))]
pub trait Service<R: ServiceRole>: Send + Sync + 'static {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> impl Future<Output = Result<R::Resp, McpError>> + MaybeSendFuture + '_;
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_;
    fn get_info(&self) -> R::Info;
    /// The protocol versions this service can speak, bounding what `initialize`
    /// negotiation may agree to.
    ///
    /// Servers normally override
    /// [`ServerHandler::supported_protocol_versions`] instead of this method;
    /// the blanket `Service` impl forwards to it. This method exists so the
    /// transport and handshake layers, which see only a `Service`, can read the
    /// list and avoid agreeing to a version the server cannot serve.
    ///
    /// [`ServerHandler::supported_protocol_versions`]: crate::handler::server::ServerHandler::supported_protocol_versions
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

#[cfg(feature = "local")]
pub trait Service<R: ServiceRole>: 'static {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> impl Future<Output = Result<R::Resp, McpError>> + MaybeSendFuture + '_;
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_;
    fn get_info(&self) -> R::Info;
    /// The protocol versions this service can speak.
    ///
    /// See the non-`local` variant of this trait for details.
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

pub trait ServiceExt<R: ServiceRole>: Service<R> + Sized {
    /// Convert this service to a dynamic boxed service
    ///
    /// This could be very helpful when you want to store the services in a collection
    fn into_dyn(self) -> Box<dyn DynService<R>> {
        Box::new(self)
    }
    /// Initialize the protocol over `transport` and return a running service.
    ///
    /// On a server, this waits for peer input that establishes a protocol
    /// lifecycle, such as a legacy `initialize` request. A stdio server normally
    /// runs as a child process of an MCP client; starting it in a terminal with
    /// no protocol input leaves this future pending.
    ///
    /// That wait has no limit of its own: a client that only sends requests
    /// which establish no lifecycle, such as `ping`, keeps the future pending.
    /// When the peer is untrusted, wrap the call in a deadline such as
    /// [`tokio::time::timeout`] or cancel the token given to
    /// [`Self::serve_with_ct`]. Either one drops the transport.
    ///
    /// Once this returns, the service handles messages in the background and
    /// other asynchronous work can run. Use [`RunningService::waiting`] to wait
    /// for shutdown or [`RunningService::cancel`] to stop the running service.
    /// Use [`Self::serve_with_ct`] to supply a cancellation token during startup.
    fn serve<T, E, A>(
        self,
        transport: T,
    ) -> impl Future<Output = Result<RunningService<R, Self>, R::InitializeError>> + MaybeSendFuture
    where
        T: IntoTransport<R, E, A>,
        E: std::error::Error + Send + Sync + 'static,
        Self: Sized,
    {
        Self::serve_with_ct(self, transport, Default::default())
    }
    /// Initialize and run the service with the supplied cancellation token.
    ///
    /// Like [`Self::serve`], this waits for protocol initialization before
    /// returning a [`RunningService`]. Cancelling `ct` interrupts initialization
    /// or signals shutdown of the running service.
    ///
    /// Transport shutdown can have additional constraints: Tokio's standard
    /// input uses a blocking read that cancellation cannot interrupt. See
    /// <https://docs.rs/tokio/latest/tokio/io/fn.stdin.html>.
    fn serve_with_ct<T, E, A>(
        self,
        transport: T,
        ct: CancellationToken,
    ) -> impl Future<Output = Result<RunningService<R, Self>, R::InitializeError>> + MaybeSendFuture
    where
        T: IntoTransport<R, E, A>,
        E: std::error::Error + Send + Sync + 'static,
        Self: Sized;
}

impl<R: ServiceRole> Service<R> for Box<dyn DynService<R>> {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> impl Future<Output = Result<R::Resp, McpError>> + MaybeSendFuture + '_ {
        DynService::handle_request(self.as_ref(), request, context)
    }

    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        DynService::handle_notification(self.as_ref(), notification, context)
    }

    fn get_info(&self) -> R::Info {
        DynService::get_info(self.as_ref())
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        DynService::supported_protocol_versions(self.as_ref())
    }
}

#[cfg(not(feature = "local"))]
pub trait DynService<R: ServiceRole>: Send + Sync {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> MaybeBoxFuture<'_, Result<R::Resp, McpError>>;
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> MaybeBoxFuture<'_, Result<(), McpError>>;
    fn get_info(&self) -> R::Info;
    /// See [`Service::supported_protocol_versions`].
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

#[cfg(feature = "local")]
pub trait DynService<R: ServiceRole> {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> MaybeBoxFuture<'_, Result<R::Resp, McpError>>;
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> MaybeBoxFuture<'_, Result<(), McpError>>;
    fn get_info(&self) -> R::Info;
    /// See [`Service::supported_protocol_versions`].
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

impl<R: ServiceRole, S: Service<R>> DynService<R> for S {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> MaybeBoxFuture<'_, Result<R::Resp, McpError>> {
        Box::pin(self.handle_request(request, context))
    }
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> MaybeBoxFuture<'_, Result<(), McpError>> {
        Box::pin(self.handle_notification(notification, context))
    }
    fn get_info(&self) -> R::Info {
        self.get_info()
    }
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Service::supported_protocol_versions(self)
    }
}

#[cfg(not(target_has_atomic = "64"))]
pub(crate) use std::sync::atomic::AtomicU32 as AtomicCounter;
#[cfg(target_has_atomic = "64")]
pub(crate) use std::sync::atomic::AtomicU64 as AtomicCounter;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Deref,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

pub trait RequestIdProvider: Send + Sync + 'static {
    fn next_request_id(&self) -> RequestId;
}

pub trait ProgressTokenProvider: Send + Sync + 'static {
    fn next_progress_token(&self) -> ProgressToken;
}

pub type AtomicU32RequestIdProvider = AtomicU32Provider;
pub type AtomicU32ProgressTokenProvider = AtomicU32Provider;

pub(crate) fn remove_pending_request<T>(
    pending_requests: &mut HashMap<RequestId, T>,
    response_id: &RequestId,
) -> Option<T> {
    pending_requests.remove(response_id).or_else(|| {
        response_id
            .numeric_string_value()
            .and_then(|id| pending_requests.remove(&RequestId::Number(id)))
    })
}

/// [`remove_pending_request`] for the requests that lost their response waiter.
fn remove_unanswered_request(unanswered: &mut HashSet<RequestId>, response_id: &RequestId) {
    if !unanswered.remove(response_id)
        && let Some(id) = response_id.numeric_string_value()
    {
        unanswered.remove(&RequestId::Number(id));
    }
}

#[derive(Debug, Default)]
pub struct AtomicU32Provider {
    id: AtomicCounter,
}

impl RequestIdProvider for AtomicU32Provider {
    fn next_request_id(&self) -> RequestId {
        let id = self.id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        RequestId::Number(id as _)
    }
}

impl ProgressTokenProvider for AtomicU32Provider {
    fn next_progress_token(&self) -> ProgressToken {
        let id = self.id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ProgressToken(NumberOrString::Number(id as _))
    }
}

#[doc(hidden)]
pub trait ProgressNotificationToken {
    fn progress_token(&self) -> Option<&ProgressToken>;
}

#[cfg(feature = "server")]
impl ProgressNotificationToken for ClientNotification {
    fn progress_token(&self) -> Option<&ProgressToken> {
        match self {
            ClientNotification::ProgressNotification(notification) => {
                Some(&notification.params.progress_token)
            }
            _ => None,
        }
    }
}

#[cfg(feature = "client")]
impl ProgressNotificationToken for ServerNotification {
    fn progress_token(&self) -> Option<&ProgressToken> {
        match self {
            ServerNotification::ProgressNotification(notification) => {
                Some(&notification.params.progress_token)
            }
            _ => None,
        }
    }
}

type Responder<T> = tokio::sync::oneshot::Sender<T>;
#[derive(Debug)]
struct PendingResponse<T> {
    responder: Responder<T>,
    is_subscription: bool,
}
/// The requests of this side in flight. The three parts change together, so
/// they are kept behind one lock.
#[derive(Debug)]
struct Responses<T> {
    /// The waiters of the requests that are still pending.
    pending: HashMap<RequestId, PendingResponse<T>>,
    /// Requests of this side that lost their response waiter while still
    /// pending: the waiter timed out or the subscription lagged, and a
    /// cancellation was queued; or the service loop stopped reading. That
    /// cancellation is still due. The service loop forgets a request when it
    /// hands the cancellation to the transport, reads a response, or fails to
    /// send the request.
    unanswered: HashSet<RequestId>,
    /// Set when the service loop ends. No request is marked unanswered
    /// afterwards: nothing would forget it.
    ended: bool,
}

impl<T> Default for Responses<T> {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
            unanswered: HashSet::new(),
            ended: false,
        }
    }
}

impl<T> Responses<T> {
    /// See [`PeerState::settle`].
    fn settle(&mut self, response_id: &RequestId) -> Option<PendingResponse<T>> {
        remove_unanswered_request(&mut self.unanswered, response_id);
        remove_pending_request(&mut self.pending, response_id)
    }

    /// See [`PeerState::cancellation_due`].
    fn cancellation_due(&mut self, id: &RequestId) -> bool {
        let unanswered = self.unanswered.remove(id);
        unanswered || self.pending.contains_key(id)
    }

    /// Marks a request that lost its waiter while still pending, for a caller
    /// that has queued the cancellation.
    fn mark_unanswered(&mut self, id: RequestId) {
        if !self.ended {
            self.unanswered.insert(id);
        }
    }
}

/// Shared with response waiters so timeout cleanup does not depend on a write.
#[derive(Debug)]
struct PeerState<T, N> {
    responses: std::sync::Mutex<Responses<T>>,
    subscription_channels: std::sync::RwLock<SubscriptionChannelMap<N>>,
    timeout_cancellation_semaphore: OnceLock<Arc<Semaphore>>,
}

impl<T, N> PeerState<T, N> {
    fn new() -> Self {
        Self {
            responses: Default::default(),
            subscription_channels: Default::default(),
            timeout_cancellation_semaphore: OnceLock::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Responses<T>> {
        match self.responses.lock() {
            Ok(responses) => responses,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Takes the waiter of the request that a response with this id answers.
    /// A cancellation of that request is no longer due.
    fn settle(&self, response_id: &RequestId) -> Option<PendingResponse<T>> {
        self.lock().settle(response_id)
    }

    /// Whether a cancellation that this side created for its own request is
    /// still due. It is due while the request has a registered waiter, and
    /// once for a request marked unanswered: the mark is taken here. It is
    /// not due for any other request: the service loop read a response to it,
    /// failed to send it, rejected it while closing, or took its waiter after
    /// sending an earlier cancellation; or the request lost its waiter and no
    /// cancellation could be queued for it.
    fn cancellation_due(&self, id: &RequestId) -> bool {
        self.lock().cancellation_due(id)
    }
}

// Peer clones can outlive the service task, but must not keep its responders or
// the map's backing allocation alive after shutdown (including task unwinding).
struct PendingResponsesGuard<T, N>(Arc<PeerState<T, N>>);

impl<T, N> Drop for PendingResponsesGuard<T, N> {
    fn drop(&mut self) {
        let (pending, unanswered) = {
            let mut responses = self.0.lock();
            responses.ended = true;
            (
                std::mem::take(&mut responses.pending),
                std::mem::take(&mut responses.unanswered),
            )
        };
        drop((pending, unanswered));
    }
}

// RequestHandle's public peer, id and receiver can be replaced or swapped.
// Keep cleanup tied to the original peer and request; is_closed() checks preserve
// the original response waiter when its receiver has moved to another handle.
#[derive(Debug)]
pub(crate) struct RequestRegistration<T, N> {
    id: RequestId,
    timed_out: AtomicBool,
    /// Set by the service loop, under the lock on the responses, when it takes
    /// the request off the outbound queue. From then on a request without a
    /// registered responder is over, unless it is marked unanswered.
    taken: AtomicBool,
    // Follow the original peer without extending its subscriptions' lifetime
    // when the public handle is retargeted and the original peer shuts down.
    state: Weak<PeerState<T, N>>,
}

type SharedPeerState<R> =
    Arc<PeerState<Result<<R as ServiceRole>::PeerResp, ServiceError>, <R as ServiceRole>::PeerNot>>;
type SharedRequestRegistration<R> = Arc<
    RequestRegistration<
        Result<<R as ServiceRole>::PeerResp, ServiceError>,
        <R as ServiceRole>::PeerNot,
    >,
>;

type ProgressTimeoutWatchers = Arc<tokio::sync::RwLock<HashMap<ProgressToken, mpsc::Sender<()>>>>;
type SubscriptionChannel<N> = (mpsc::Sender<N>, usize);
type SubscriptionChannelMap<N> = HashMap<RequestId, SubscriptionChannel<N>>;

/// How many cancelled requests the serve loop remembers the progress gates of
/// after their handlers finished. Older ones are forgotten first.
const CANCELLED_PROGRESS_TOKENS: usize = 1024;

/// Whether progress for a peer request may still be written.
#[derive(Clone, Default)]
struct ProgressGate {
    closed: CancellationToken,
    /// The reason the peer gave when it cancelled the request.
    reason: Arc<OnceLock<Option<String>>>,
}

impl ProgressGate {
    fn close(&self, reason: Option<String>) {
        let _ = self.reason.set(reason);
        self.closed.cancel();
    }

    fn dropped(&self) -> ServiceError {
        ServiceError::Cancelled {
            reason: self.reason.get().cloned().flatten(),
        }
    }
}

/// A peer request that named a progress token.
struct RequestGate {
    token: ProgressToken,
    gate: ProgressGate,
    /// Whether its handler is still running.
    live: bool,
}

/// The progress tokens named by the peer's requests, so that the serve loop can
/// tell which request an outbound progress notification reports on.
///
/// Each request has its own gate, closed when the peer cancels that request. A
/// progress notification sent from a request's handler carries that request's
/// id (the handler runs inside [`ORIGINATING_REQUEST`]) and is held by its gate.
/// One sent from elsewhere (a spawned task, or a retained [`Peer`]) is held by
/// the gate of the newest request still remembered that named its token. Such
/// progress cannot be traced to its request: while a cancelled request whose
/// handler keeps running shares its token with a newer request, progress it
/// sends from a spawned task passes the newer request's open gate. Progress writes are
/// polled by the serve loop itself under the gate, so none that has not reached
/// the transport is written once the loop has read the cancellation. The gate
/// of a cancelled request is kept after its handler finished (up to
/// [`CANCELLED_PROGRESS_TOKENS`] of them), because a progress notification for
/// it can still be queued or be sent through a retained [`Peer`]; it is
/// forgotten when a new request names the token.
struct InboundProgress {
    by_request: HashMap<RequestId, RequestGate>,
    /// For each token, the requests in `by_request` that named it, oldest first.
    by_token: HashMap<ProgressToken, Vec<RequestId>>,
    /// The cancelled requests kept after their handlers finished, oldest first.
    cancelled: VecDeque<RequestId>,
    /// How many requests `cancelled` keeps.
    capacity: usize,
}

impl Default for InboundProgress {
    fn default() -> Self {
        Self::with_capacity(CANCELLED_PROGRESS_TOKENS)
    }
}

impl InboundProgress {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            by_request: HashMap::new(),
            by_token: HashMap::new(),
            cancelled: VecDeque::new(),
            capacity,
        }
    }

    fn insert(&mut self, id: RequestId, token: ProgressToken) {
        self.remove(&id);
        // Requests that named this token and have finished (cancelled ones are
        // kept) are no longer the newest one for it: forget them.
        let finished: Vec<RequestId> = self
            .by_token
            .get(&token)
            .into_iter()
            .flatten()
            .filter(|earlier| self.by_request.get(*earlier).is_some_and(|e| !e.live))
            .cloned()
            .collect();
        for earlier in &finished {
            self.remove(earlier);
        }
        self.by_token
            .entry(token.clone())
            .or_default()
            .push(id.clone());
        self.by_request.insert(
            id,
            RequestGate {
                token,
                gate: ProgressGate::default(),
                live: true,
            },
        );
    }

    /// The gate of a progress notification naming `token`, sent from the
    /// handler of `origin` if any: that request's gate if it named the token,
    /// otherwise the gate of the newest request that named it.
    fn gate(&self, origin: Option<&RequestId>, token: &ProgressToken) -> Option<&ProgressGate> {
        if let Some(entry) = origin.and_then(|id| self.by_request.get(id))
            && entry.token == *token
        {
            return Some(&entry.gate);
        }
        let newest = self.by_token.get(token)?.last()?;
        self.by_request.get(newest).map(|entry| &entry.gate)
    }

    /// The peer cancelled the request: no more of its progress is written.
    fn cancel(&mut self, id: &RequestId, reason: Option<String>) {
        if let Some(entry) = self.by_request.get(id) {
            entry.gate.close(reason);
        }
    }

    /// The handler of the request finished.
    fn finish(&mut self, id: &RequestId) {
        let Some(entry) = self.by_request.get_mut(id) else {
            return;
        };
        if !entry.live {
            return;
        }
        if !entry.gate.closed.is_cancelled() {
            self.remove(id);
            return;
        }
        entry.live = false;
        self.cancelled.push_back(id.clone());
        while self.cancelled.len() > self.capacity {
            if let Some(oldest) = self.cancelled.pop_front() {
                self.remove(&oldest);
            }
        }
    }

    /// Forgets the request.
    fn remove(&mut self, id: &RequestId) {
        let Some(entry) = self.by_request.remove(id) else {
            return;
        };
        if !entry.live {
            self.cancelled.retain(|kept| kept != id);
        }
        if let Some(ids) = self.by_token.get_mut(&entry.token) {
            ids.retain(|earlier| earlier != id);
            if ids.is_empty() {
                self.by_token.remove(&entry.token);
            }
        }
    }
}

/// The progress token of a custom notification that is, on the wire, a
/// `notifications/progress`.
#[cfg(any(feature = "client", feature = "server"))]
fn custom_progress_token(notification: &crate::model::CustomNotification) -> Option<ProgressToken> {
    if notification.method != "notifications/progress" {
        return None;
    }
    let token = notification.params.as_ref()?.get("progressToken")?;
    serde_json::from_value(token.clone()).ok()
}

/// A handle to a remote request
///
/// You can cancel it by call [`RequestHandle::cancel`] with a reason,
///
/// or wait for response by call [`RequestHandle::await_response`]
#[derive(Debug)]
#[non_exhaustive]
pub struct RequestHandle<R: ServiceRole> {
    pub rx: tokio::sync::oneshot::Receiver<Result<R::PeerResp, ServiceError>>,
    pub options: PeerRequestOptions,
    pub peer: Peer<R>,
    pub id: RequestId,
    pub progress_token: ProgressToken,
    // The weak sender identifies the original watcher if public fields change.
    progress_reset_rx: Option<(mpsc::Receiver<()>, mpsc::WeakSender<()>)>,
    registration: SharedRequestRegistration<R>,
}

impl<R: ServiceRole> RequestHandle<R> {
    pub const REQUEST_TIMEOUT_REASON: &str = "request timeout";
    pub const REQUEST_MAX_TOTAL_TIMEOUT_REASON: &str = "maximum total timeout exceeded";

    /// Wait for the response, subject to the configured timeouts.
    ///
    /// Timeout cancellation is best-effort and may be dropped when the outbound
    /// queue or the per-peer timeout cancellation limit is full. It is not sent
    /// once the service loop has read a response to the request. Local request
    /// state is removed regardless; stalled writes can still delay graceful quit.
    pub async fn await_response(mut self) -> Result<R::PeerResp, ServiceError> {
        let timeout = self.options.timeout;
        let max_total_timeout = self.options.max_total_timeout;
        let reset_timeout_on_progress = self.options.reset_timeout_on_progress;

        let has_progress_reset_rx = self.progress_reset_rx.is_some();
        let progress_token = self.progress_token.clone();

        let result = match (timeout, max_total_timeout, reset_timeout_on_progress) {
            (Some(timeout), None, false) => match tokio::time::timeout(timeout, &mut self.rx).await
            {
                Ok(response) => response,
                Err(_) => {
                    let error = Err(ServiceError::Timeout { timeout });
                    // cancel this request
                    self.send_timeout_cancel_notification(Self::REQUEST_TIMEOUT_REASON);
                    Ok(error)
                }
            },
            (None, None, _) => (&mut self.rx).await,
            _ => {
                self.await_response_with_progress_timeout(
                    timeout,
                    max_total_timeout,
                    reset_timeout_on_progress,
                )
                .await
            }
        };

        // A closed response sender also needs cleanup, but public fields may
        // now identify an unrelated request. Preserve the existing cleanup
        // policy for delivered results and timeouts.
        let cleanup_registration = result.is_ok() || self.names_original_request();
        if cleanup_registration {
            if result.is_err() {
                if let Some((_, original_sender)) = &self.progress_reset_rx {
                    let mut watchers = self.peer.progress_timeout_watchers.write().await;
                    if watchers.get(&progress_token).is_some_and(|sender| {
                        original_sender
                            .upgrade()
                            .is_some_and(|original| original.same_channel(sender))
                    }) {
                        watchers.remove(&progress_token);
                    }
                }
            } else {
                Self::cleanup_progress_timeout_watcher(
                    &self.peer.progress_timeout_watchers,
                    &progress_token,
                    has_progress_reset_rx,
                )
                .await;
            }
            self.peer.unregister_subscription(&self.id);
        }
        result.unwrap_or(Err(ServiceError::TransportClosed))
    }

    /// Whether the public peer and id still name the request this handle was
    /// created for.
    fn names_original_request(&self) -> bool {
        std::ptr::eq(
            Arc::as_ptr(&self.peer.state),
            self.registration.state.as_ptr(),
        ) && self.id == self.registration.id
    }

    fn send_timeout_cancel_notification(&mut self, reason: &str) {
        // Cancellation is best-effort: a stalled transport must not delay the timeout.
        self.rx.close();
        let id = self.id.clone();
        let reason = Some(reason.to_owned());
        let original = self.names_original_request();
        let registration = &self.registration;
        let Some(state) = registration.state.upgrade() else {
            registration.timed_out.store(true, Ordering::Release);
            self.peer.try_timeout_cancel_request(id, reason);
            return;
        };
        let mut responses = state.lock();
        // The request may still be queued. Publish expiration before removing
        // its responder, so the service loop cannot register a closed waiter
        // later. It is published under the lock: the loop has then either
        // taken the request already or will find it expired.
        registration.timed_out.store(true, Ordering::Release);
        // The public receiver may have been moved to another waiter.
        let unanswered = if responses
            .pending
            .get(&registration.id)
            .is_some_and(|response| response.responder.is_closed())
        {
            responses.pending.remove(&registration.id);
            true
        } else {
            // A request the loop has not taken yet is sent without its
            // expired waiter.
            !registration.taken.load(Ordering::Acquire)
        };
        let queued = self.peer.try_timeout_cancel_request(id.clone(), reason);
        // The request has lost its waiter while still pending. Mark it, so
        // that the loop sends the queued cancellation unless it reads a
        // response first.
        if queued && unanswered && original {
            responses.mark_unanswered(id);
        }
    }

    async fn await_response_with_progress_timeout(
        &mut self,
        timeout: Option<Duration>,
        max_total_timeout: Option<Duration>,
        reset_timeout_on_progress: bool,
    ) -> Result<Result<R::PeerResp, ServiceError>, tokio::sync::oneshot::error::RecvError> {
        let mut idle_sleep =
            timeout.map(|timeout| (timeout, Box::pin(tokio::time::sleep(timeout))));
        let mut max_total_sleep =
            max_total_timeout.map(|timeout| (timeout, Box::pin(tokio::time::sleep(timeout))));

        loop {
            tokio::select! {
                biased;

                response = &mut self.rx => {
                    return response;
                }
                _ = async {
                    if let Some((_, sleep)) = idle_sleep.as_mut() {
                        sleep.as_mut().await;
                    }
                }, if idle_sleep.is_some() => {
                    if let Some((timeout, _)) = idle_sleep.as_ref() {
                        self.send_timeout_cancel_notification(Self::REQUEST_TIMEOUT_REASON);
                        return Ok(Err(ServiceError::Timeout { timeout: *timeout }));
                    }
                }
                _ = async {
                    if let Some((_, sleep)) = max_total_sleep.as_mut() {
                        sleep.as_mut().await;
                    }
                }, if max_total_sleep.is_some() => {
                    if let Some((timeout, _)) = max_total_sleep.as_ref() {
                        self.send_timeout_cancel_notification(Self::REQUEST_MAX_TOTAL_TIMEOUT_REASON);
                        return Ok(Err(ServiceError::Timeout { timeout: *timeout }));
                    }
                }
                progress = async {
                    match self.progress_reset_rx.as_mut() {
                        Some((rx, _)) => rx.recv().await,
                        None => None,
                    }
                }, if reset_timeout_on_progress && idle_sleep.is_some() && self.progress_reset_rx.is_some() => {
                    if progress.is_some()
                        && let Some((timeout, sleep)) = idle_sleep.as_mut() {
                            sleep.as_mut().reset(tokio::time::Instant::now() + *timeout);
                        }
                }
            }
        }
    }

    /// Cancel this request.
    ///
    /// The notification is sent only while the request is still pending. Once
    /// the service loop has read a response to it, the loop sends nothing and
    /// reports success.
    ///
    /// # Errors
    ///
    /// Returns a transport error when the service loop has stopped, or when
    /// the notification cannot be sent.
    pub async fn cancel(self, reason: Option<String>) -> Result<(), ServiceError> {
        Self::cleanup_progress_timeout_watcher(
            &self.peer.progress_timeout_watchers,
            &self.progress_token,
            self.progress_reset_rx.is_some(),
        )
        .await;
        self.peer.unregister_subscription(&self.id);
        self.peer.cancel_pending_request(self.id, reason).await
    }

    async fn cleanup_progress_timeout_watcher(
        progress_timeout_watchers: &ProgressTimeoutWatchers,
        progress_token: &ProgressToken,
        has_progress_reset_rx: bool,
    ) {
        if has_progress_reset_rx {
            progress_timeout_watchers
                .write()
                .await
                .remove(progress_token);
        }
    }
}

#[derive(Debug)]
pub(crate) enum PeerSinkMessage<R: ServiceRole> {
    Request {
        request: R::Req,
        id: RequestId,
        responder: Responder<Result<R::PeerResp, ServiceError>>,
        registration: SharedRequestRegistration<R>,
    },
    Notification {
        notification: R::Not,
        /// The peer request whose handler sent it, if any.
        origin: Option<RequestId>,
        /// Set on a `notifications/cancelled` the SDK creates for a request
        /// of this side: the service loop hands it to the transport only
        /// while that request is still pending.
        cancels_pending: Option<RequestId>,
        responder: Responder<Result<(), ServiceError>>,
        cancellation_permit: Option<OwnedSemaphorePermit>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct ClientRequestMetadata {
    pub protocol_version: ProtocolVersion,
    pub client_info: Implementation,
    pub client_capabilities: ClientCapabilities,
}

/// An interface to fetch the remote client or server
///
/// For general purpose, call [`Peer::send_request`] or [`Peer::send_notification`] to send message to remote peer.
///
/// To create a cancellable request, call [`Peer::send_request_with_option`].
pub struct Peer<R: ServiceRole> {
    tx: mpsc::Sender<PeerSinkMessage<R>>,
    request_id_provider: Arc<dyn RequestIdProvider>,
    progress_token_provider: Arc<dyn ProgressTokenProvider>,
    progress_timeout_watchers: ProgressTimeoutWatchers,
    info: Arc<std::sync::RwLock<Option<Arc<R::PeerInfo>>>>,
    client_request_metadata: Arc<OnceLock<ClientRequestMetadata>>,
    inline_protocol_version: Arc<OnceLock<ProtocolVersion>>,
    state: SharedPeerState<R>,
    #[cfg(feature = "client")]
    response_cache: client::cache::PeerResponseCache<R>,
}

impl<R: Clone + ServiceRole> Clone for Peer<R>
where
    R::PeerInfo: Clone,
{
    fn clone(&self) -> Peer<R> {
        Self {
            tx: self.tx.clone(),
            request_id_provider: self.request_id_provider.clone(),
            progress_token_provider: self.progress_token_provider.clone(),
            progress_timeout_watchers: self.progress_timeout_watchers.clone(),
            info: self.info.clone(),
            client_request_metadata: self.client_request_metadata.clone(),
            inline_protocol_version: self.inline_protocol_version.clone(),
            state: self.state.clone(),
            #[cfg(feature = "client")]
            response_cache: self.response_cache.clone(),
        }
    }
}

impl<R: ServiceRole> std::fmt::Debug for Peer<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerSink")
            .field("tx", &self.tx)
            .field("is_client", &R::IS_CLIENT)
            .finish()
    }
}

type ProxyOutbound<R> = mpsc::Receiver<PeerSinkMessage<R>>;

#[derive(Debug, Default)]
#[non_exhaustive]
pub struct PeerRequestOptions {
    pub timeout: Option<Duration>,
    pub meta: Option<RequestMetaObject>,
    /// Reset the request timeout when a matching progress notification is received.
    pub reset_timeout_on_progress: bool,
    /// Maximum total time to wait for the request, regardless of progress notifications.
    pub max_total_timeout: Option<Duration>,
}

impl PeerRequestOptions {
    pub fn no_options() -> Self {
        Self::default()
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout: Some(timeout),
            ..Self::default()
        }
    }

    /// Adds request metadata while preserving any other configured options.
    ///
    /// Explicit values take precedence over discover-lifecycle metadata defaults.
    pub fn with_meta(mut self, meta: RequestMetaObject) -> Self {
        self.meta = Some(meta);
        self
    }

    pub fn reset_timeout_on_progress(mut self) -> Self {
        self.reset_timeout_on_progress = true;
        self
    }

    pub fn with_max_total_timeout(mut self, timeout: Duration) -> Self {
        self.max_total_timeout = Some(timeout);
        self
    }
}

impl<R: ServiceRole> Peer<R> {
    const CLIENT_CHANNEL_BUFFER_SIZE: usize = 1024;
    pub(crate) fn new(
        request_id_provider: Arc<dyn RequestIdProvider>,
        peer_info: Option<R::PeerInfo>,
    ) -> (Peer<R>, ProxyOutbound<R>) {
        let (tx, rx) = mpsc::channel(Self::CLIENT_CHANNEL_BUFFER_SIZE);
        (
            Self {
                tx,
                request_id_provider,
                progress_token_provider: Arc::new(AtomicU32ProgressTokenProvider::default()),
                progress_timeout_watchers: Default::default(),
                info: Arc::new(std::sync::RwLock::new(peer_info.map(Arc::new))),
                client_request_metadata: Default::default(),
                inline_protocol_version: Default::default(),
                state: Arc::new(PeerState::new()),
                #[cfg(feature = "client")]
                response_cache: Default::default(),
            },
            rx,
        )
    }
    /// Send a notification to the peer and wait until the transport has sent it.
    ///
    /// For a progress notification of a peer request that the peer has
    /// cancelled, nothing the transport has not yet accepted is written: if the
    /// cancellation is read before the send completes, the send is abandoned and
    /// this returns [`ServiceError::Cancelled`] with the peer's reason. Bytes the
    /// transport had already accepted (for stdio, the frame encoded into its
    /// write buffer) count as sent and may still reach the peer.
    ///
    /// Sent from a request handler, the notification is held to that request's
    /// cancellation. Sent from elsewhere (a spawned task, or a `Peer` kept after
    /// the handler returned), it is held to the newest peer request still
    /// remembered that named its progress token.
    pub async fn send_notification(&self, notification: R::Not) -> Result<(), ServiceError> {
        let (responder, receiver) = tokio::sync::oneshot::channel();
        let origin = ORIGINATING_REQUEST.try_with(|id| id.clone()).ok();
        self.tx
            .send(PeerSinkMessage::Notification {
                notification,
                origin,
                cancels_pending: None,
                responder,
                cancellation_permit: None,
            })
            .await
            .map_err(|_m| ServiceError::TransportClosed)?;
        receiver.await.map_err(|_e| ServiceError::TransportClosed)?
    }
    pub async fn send_request(&self, request: R::Req) -> Result<R::PeerResp, ServiceError> {
        self.send_request_with_option(request, PeerRequestOptions::no_options())
            .await?
            .await_response()
            .await
    }

    pub async fn send_cancellable_request(
        &self,
        request: R::Req,
        options: PeerRequestOptions,
    ) -> Result<RequestHandle<R>, ServiceError> {
        self.send_request_with_option(request, options).await
    }

    pub async fn send_request_with_option(
        &self,
        request: R::Req,
        options: PeerRequestOptions,
    ) -> Result<RequestHandle<R>, ServiceError> {
        self.send_request_with_option_and_subscription(request, options, None)
            .await
    }

    async fn send_request_with_option_and_subscription(
        &self,
        mut request: R::Req,
        options: PeerRequestOptions,
        subscription_sender: Option<SubscriptionChannel<R::PeerNot>>,
    ) -> Result<RequestHandle<R>, ServiceError> {
        R::enforce_outbound_request(self)?;
        if let Ok(originating) = ORIGINATING_REQUEST.try_with(|id| id.clone()) {
            request
                .extensions_mut()
                .insert(OriginatingRequestId(originating));
        }
        let id = self.request_id_provider.next_request_id();
        let progress_token = self.progress_token_provider.next_progress_token();
        if let Some(metadata) = self.client_request_metadata.get() {
            let meta = request.get_meta_mut();
            meta.set_protocol_version(metadata.protocol_version.clone());
            meta.set_client_info(metadata.client_info.clone());
            meta.set_client_capabilities(metadata.client_capabilities.clone());
        }
        if let Some(meta) = options.meta.clone() {
            request.get_meta_mut().extend(meta);
        }
        request
            .get_meta_mut()
            .set_progress_token(progress_token.clone());
        let registration = Arc::new(RequestRegistration {
            id: id.clone(),
            timed_out: AtomicBool::new(false),
            taken: AtomicBool::new(false),
            state: Arc::downgrade(&self.state),
        });
        let (responder, receiver) = tokio::sync::oneshot::channel();
        let progress_reset_rx = if options.reset_timeout_on_progress && options.timeout.is_some() {
            let (sender, receiver) = mpsc::channel(1);
            let original_sender = sender.downgrade();
            self.progress_timeout_watchers
                .write()
                .await
                .insert(progress_token.clone(), sender);
            Some((receiver, original_sender))
        } else {
            None
        };
        if let Some(channel) = subscription_sender {
            self.subscription_channels_write()
                .insert(id.clone(), channel);
        }
        if self
            .tx
            .send(PeerSinkMessage::Request {
                request,
                id: id.clone(),
                responder,
                registration: registration.clone(),
            })
            .await
            .is_err()
        {
            if progress_reset_rx.is_some() {
                self.progress_timeout_watchers
                    .write()
                    .await
                    .remove(&progress_token);
            }
            self.unregister_subscription(&id);
            return Err(ServiceError::TransportClosed);
        }
        Ok(RequestHandle {
            id,
            rx: receiver,
            progress_token,
            options,
            peer: self.clone(),
            progress_reset_rx,
            registration,
        })
    }

    #[cfg(feature = "client")]
    pub(crate) async fn send_subscription_request(
        &self,
        request: R::Req,
        options: PeerRequestOptions,
        channel_capacity: usize,
    ) -> Result<(RequestHandle<R>, mpsc::Receiver<R::PeerNot>), ServiceError> {
        let (sender, receiver) = mpsc::channel(channel_capacity);
        let handle = self
            .send_request_with_option_and_subscription(
                request,
                options,
                Some((sender, channel_capacity)),
            )
            .await?;
        Ok((handle, receiver))
    }

    fn subscription_sender(&self, id: &RequestId) -> Option<SubscriptionChannel<R::PeerNot>> {
        self.subscription_channels_read().get(id).cloned()
    }

    pub(crate) fn unregister_subscription(&self, id: &RequestId) {
        self.subscription_channels_write().remove(id);
    }

    fn subscription_channels_read(
        &self,
    ) -> std::sync::RwLockReadGuard<'_, SubscriptionChannelMap<R::PeerNot>> {
        match self.state.subscription_channels.read() {
            Ok(channels) => channels,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn subscription_channels_write(
        &self,
    ) -> std::sync::RwLockWriteGuard<'_, SubscriptionChannelMap<R::PeerNot>> {
        match self.state.subscription_channels.write() {
            Ok(channels) => channels,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Returns whether the cancellation was queued.
    fn try_timeout_cancel_request(&self, id: RequestId, reason: Option<String>) -> bool {
        let Ok(permit) = self
            .state
            .timeout_cancellation_semaphore
            .get_or_init(|| Arc::new(Semaphore::new(Self::CLIENT_CHANNEL_BUFFER_SIZE)))
            .clone()
            .try_acquire_owned()
        else {
            tracing::debug!(%id, "timeout cancellation limit reached; dropping notification");
            return false;
        };
        self.try_send_cancellation(id, reason, Some(permit))
    }

    /// Best-effort cancellation of a request this side sent. The service loop
    /// sends it only while the request is still pending. Returns whether the
    /// cancellation was queued.
    pub(crate) fn try_cancel_request(&self, id: RequestId, reason: Option<String>) -> bool {
        self.try_send_cancellation(id, reason, None)
    }

    fn cancelled_notification(id: RequestId, reason: Option<String>) -> R::Not {
        CancelledNotification {
            params: CancelledNotificationParam {
                request_id: Some(id),
                reason,
                meta: None,
            },
            method: crate::model::CancelledNotificationMethod,
            extensions: Default::default(),
        }
        .into()
    }

    /// Returns whether the cancellation was queued.
    fn try_send_cancellation(
        &self,
        id: RequestId,
        reason: Option<String>,
        cancellation_permit: Option<OwnedSemaphorePermit>,
    ) -> bool {
        let (responder, _receiver) = tokio::sync::oneshot::channel();
        if let Err(error) = self.tx.try_send(PeerSinkMessage::Notification {
            notification: Self::cancelled_notification(id.clone(), reason),
            origin: None,
            cancels_pending: Some(id),
            responder,
            cancellation_permit,
        }) {
            tracing::debug!(%error, "cancellation notification could not be queued");
            return false;
        }
        true
    }

    /// Cancel a request this side sent, and wait until the service loop has
    /// dealt with the `notifications/cancelled`.
    ///
    /// The loop hands it to the transport only while the request is still
    /// pending. Otherwise the loop sends nothing and reports success.
    async fn cancel_pending_request(
        &self,
        id: RequestId,
        reason: Option<String>,
    ) -> Result<(), ServiceError> {
        let (responder, receiver) = tokio::sync::oneshot::channel();
        self.tx
            .send(PeerSinkMessage::Notification {
                notification: Self::cancelled_notification(id.clone(), reason),
                origin: None,
                cancels_pending: Some(id),
                responder,
                cancellation_permit: None,
            })
            .await
            .map_err(|_m| ServiceError::TransportClosed)?;
        receiver.await.map_err(|_e| ServiceError::TransportClosed)?
    }

    async fn notify_progress_timeout_watcher(&self, progress_token: &ProgressToken) {
        let sender = self
            .progress_timeout_watchers
            .read()
            .await
            .get(progress_token)
            .cloned();
        if let Some(sender) = sender {
            match sender.try_send(()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::trace!(?progress_token, "progress timeout watcher channel is full");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.progress_timeout_watchers
                        .write()
                        .await
                        .remove(progress_token);
                }
            }
        }
    }

    /// Snapshot of the peer's handshake info.
    pub fn peer_info(&self) -> Option<Arc<R::PeerInfo>> {
        self.info.read().expect("peer info lock poisoned").clone()
    }

    /// Stores the peer's handshake info, overwriting any previous value.
    pub fn set_peer_info(&self, info: R::PeerInfo) {
        *self.info.write().expect("peer info lock poisoned") = Some(Arc::new(info));
    }

    #[cfg(feature = "client")]
    pub(crate) fn set_client_request_metadata(&self, metadata: ClientRequestMetadata) {
        let result = self.client_request_metadata.set(metadata);
        debug_assert!(result.is_ok(), "client request metadata set more than once");
    }

    /// Marks an inline lifecycle session that opened on `protocol_version`.
    #[cfg(feature = "server")]
    pub(crate) fn set_inline_protocol_version(&self, protocol_version: ProtocolVersion) {
        let result = self.inline_protocol_version.set(protocol_version);
        debug_assert!(result.is_ok(), "inline protocol version set more than once");
    }

    /// The version an inline lifecycle session opened on. Such a session never
    /// stores peer info.
    #[cfg(feature = "server")]
    pub(crate) fn inline_protocol_version(&self) -> Option<&ProtocolVersion> {
        self.inline_protocol_version.get()
    }

    #[cfg(feature = "server")]
    pub(crate) fn request_metadata_required(&self) -> bool {
        self.inline_protocol_version.get().is_some()
    }

    pub fn is_transport_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

#[derive(Debug)]
pub struct RunningService<R: ServiceRole, S: Service<R>> {
    service: Arc<S>,
    peer: Peer<R>,
    handle: Option<tokio::task::JoinHandle<QuitReason>>,
    cancellation_token: CancellationToken,
    dg: DropGuard,
}
impl<R: ServiceRole, S: Service<R>> Deref for RunningService<R, S> {
    type Target = Peer<R>;

    fn deref(&self) -> &Self::Target {
        &self.peer
    }
}

impl<R: ServiceRole, S: Service<R>> RunningService<R, S> {
    #[inline]
    pub fn peer(&self) -> &Peer<R> {
        &self.peer
    }
    #[inline]
    pub fn service(&self) -> &S {
        self.service.as_ref()
    }
    #[inline]
    pub fn cancellation_token(&self) -> RunningServiceCancellationToken {
        RunningServiceCancellationToken(self.cancellation_token.clone())
    }

    /// Returns true if the service has been closed or cancelled.
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.handle.is_none() || self.cancellation_token.is_cancelled()
    }

    /// Wait for the service to complete.
    ///
    /// This will block until the service loop terminates (either due to
    /// cancellation, transport closure, or an error).
    #[inline]
    pub async fn waiting(mut self) -> Result<QuitReason, tokio::task::JoinError> {
        match self.handle.take() {
            Some(handle) => handle.await,
            None => Ok(QuitReason::Closed),
        }
    }

    /// Gracefully close the connection and wait for cleanup to complete.
    ///
    /// This method cancels the service, waits for the background task to finish
    /// (which includes calling `transport.close()`), and ensures all cleanup
    /// operations complete before returning.
    ///
    /// Unlike [`cancel`](Self::cancel), this method takes `&mut self` and can be
    /// called without consuming the `RunningService`. After calling this method,
    /// the service is considered closed and subsequent operations will fail.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let mut client = ().serve(transport).await?;
    /// // ... use the client ...
    /// client.close().await?;
    /// ```
    pub async fn close(&mut self) -> Result<QuitReason, tokio::task::JoinError> {
        if let Some(handle) = self.handle.take() {
            // Disarm the drop guard so it doesn't try to cancel again
            // We need to cancel manually and wait for completion
            self.cancellation_token.cancel();
            handle.await
        } else {
            // Already closed
            Ok(QuitReason::Closed)
        }
    }

    /// Gracefully close the connection with a timeout.
    ///
    /// Similar to [`close`](Self::close), but returns after the specified timeout
    /// if the cleanup doesn't complete in time. This is useful for ensuring
    /// a bounded shutdown time.
    ///
    /// Returns `Ok(Some(reason))` if shutdown completed within the timeout,
    /// `Ok(None)` if the timeout was reached, or `Err` if there was a join error.
    pub async fn close_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<QuitReason>, tokio::task::JoinError> {
        if let Some(handle) = self.handle.take() {
            self.cancellation_token.cancel();
            match tokio::time::timeout(timeout, handle).await {
                Ok(result) => result.map(Some),
                Err(_elapsed) => {
                    tracing::warn!(
                        "close_with_timeout: cleanup did not complete within {:?}",
                        timeout
                    );
                    Ok(None)
                }
            }
        } else {
            Ok(Some(QuitReason::Closed))
        }
    }

    /// Cancel the service and wait for cleanup to complete.
    ///
    /// This consumes the `RunningService` and ensures the connection is properly
    /// closed. For a non-consuming alternative, see [`close`](Self::close).
    pub async fn cancel(mut self) -> Result<QuitReason, tokio::task::JoinError> {
        // Disarm the drop guard since we're handling cancellation explicitly
        let _ = std::mem::replace(&mut self.dg, self.cancellation_token.clone().drop_guard());
        self.close().await
    }
}

impl<R: ServiceRole, S: Service<R>> Drop for RunningService<R, S> {
    fn drop(&mut self) {
        if self.handle.is_some() && !self.cancellation_token.is_cancelled() {
            tracing::debug!(
                "RunningService dropped without explicit close(). \
                 The connection will be closed asynchronously. \
                 For guaranteed cleanup, call close() or cancel() before dropping."
            );
        }
        // The DropGuard will handle cancellation
    }
}

// use a wrapper type so we can tweak the implementation if needed
pub struct RunningServiceCancellationToken(CancellationToken);

impl RunningServiceCancellationToken {
    pub fn cancel(self) {
        self.0.cancel();
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum QuitReason {
    Cancelled,
    Closed,
    JoinError(tokio::task::JoinError),
}

/// Request execution context
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RequestContext<R: ServiceRole> {
    /// this token will be cancelled when the [`CancelledNotification`] is received.
    pub ct: CancellationToken,
    pub id: RequestId,
    pub meta: RequestMetaObject,
    pub extensions: Extensions,
    /// An interface to fetch the remote client or server
    pub peer: Peer<R>,
}

impl<R: ServiceRole> RequestContext<R> {
    /// Create a new RequestContext.
    pub fn new(id: RequestId, peer: Peer<R>) -> Self {
        Self {
            ct: CancellationToken::new(),
            id,
            meta: RequestMetaObject::default(),
            extensions: Extensions::default(),
            peer,
        }
    }
}

#[cfg(feature = "server")]
impl RequestContext<RoleServer> {
    /// The current request's protocol version, falling back to legacy handshake state.
    pub fn protocol_version(&self) -> Option<crate::model::ProtocolVersion> {
        self.meta.protocol_version().or_else(|| {
            self.peer
                .peer_info()
                .map(|info| info.protocol_version.clone())
        })
    }

    /// The current request's client implementation, falling back only for legacy sessions.
    pub fn client_info(&self) -> Option<Implementation> {
        if self.peer.request_metadata_required() {
            self.meta.client_info()
        } else {
            self.meta
                .client_info()
                .or_else(|| self.peer.peer_info().map(|info| info.client_info.clone()))
        }
    }

    /// The current request's client capabilities, falling back only for legacy sessions.
    pub fn client_capabilities(&self) -> Option<ClientCapabilities> {
        if self.peer.request_metadata_required() {
            self.meta.client_capabilities()
        } else {
            self.meta
                .client_capabilities()
                .or_else(|| self.peer.peer_info().map(|info| info.capabilities.clone()))
        }
    }
}

/// Request execution context
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NotificationContext<R: ServiceRole> {
    pub meta: NotificationMetaObject,
    pub extensions: Extensions,
    /// An interface to fetch the remote client or server
    pub peer: Peer<R>,
}

/// Use this function to skip initialization process
pub fn serve_directly<R, S, T, E, A>(
    service: S,
    transport: T,
    peer_info: Option<R::PeerInfo>,
) -> RunningService<R, S>
where
    R: ServiceRole,
    R::PeerNot: ProgressNotificationToken,
    S: Service<R>,
    T: IntoTransport<R, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    serve_directly_with_ct(service, transport, peer_info, Default::default())
}

/// Use this function to skip initialization process
pub fn serve_directly_with_ct<R, S, T, E, A>(
    service: S,
    transport: T,
    peer_info: Option<R::PeerInfo>,
    ct: CancellationToken,
) -> RunningService<R, S>
where
    R: ServiceRole,
    R::PeerNot: ProgressNotificationToken,
    S: Service<R>,
    T: IntoTransport<R, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let (peer, peer_rx) = Peer::new(Arc::new(AtomicU32RequestIdProvider::default()), peer_info);
    R::configure_direct_peer(&peer, &service.get_info());
    serve_inner(
        service,
        transport.into_transport(),
        peer,
        peer_rx,
        VecDeque::new(),
        false,
        ct,
    )
}

/// Spawn a task that may hold `!Send` state when the `local` feature is active.
///
/// Without the `local` feature this is `tokio::spawn` (requires `Future: Send + 'static`).
/// With `local` it uses `tokio::task::spawn_local` (requires only `Future: 'static`).
#[cfg(not(feature = "local"))]
fn spawn_service_task<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(future)
}

#[cfg(feature = "local")]
fn spawn_service_task<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    tokio::task::spawn_local(future)
}

/// Run the service loop over `transport`.
///
/// `initial_messages` are messages the caller already read from `transport`
/// (e.g. the first request of an `initialize`-less session). They are
/// dispatched by the loop, in order, before anything else is read from the
/// transport, so that their handlers run with the loop draining `peer_rx`.
#[instrument(skip_all)]
fn serve_inner<R, S, T>(
    service: S,
    transport: T,
    peer: Peer<R>,
    mut peer_rx: tokio::sync::mpsc::Receiver<PeerSinkMessage<R>>,
    initial_messages: VecDeque<RxJsonRpcMessage<R>>,
    input_ended: bool,
    ct: CancellationToken,
) -> RunningService<R, S>
where
    R: ServiceRole,
    R::PeerNot: ProgressNotificationToken,
    S: Service<R>,
    T: Transport<R> + 'static,
{
    const SINK_PROXY_BUFFER_SIZE: usize = 64;
    let (sink_proxy_tx, mut sink_proxy_rx) =
        tokio::sync::mpsc::channel::<TxJsonRpcMessage<R>>(SINK_PROXY_BUFFER_SIZE);
    let peer_info = peer.peer_info();
    if R::IS_CLIENT {
        tracing::info!(?peer_info, "Service started as client");
    } else {
        tracing::info!(?peer_info, "Service started as server");
    }

    let local_responder_pool = peer.state.clone();
    let mut local_ct_pool = HashMap::<RequestId, CancellationToken>::new();
    let shared_service = Arc::new(service);
    // for return
    let service = shared_service.clone();

    // let message_sink = tokio::sync::
    // let mut stream = std::pin::pin!(stream);
    let serve_loop_ct = ct.child_token();
    let peer_return: Peer<R> = peer.clone();
    let current_span = tracing::Span::current();
    // Created before the task is spawned, so that a task dropped before it
    // first runs cleans up too.
    let responders_guard = PendingResponsesGuard(local_responder_pool.clone());
    let handle = spawn_service_task(async move {
        let _responders_guard = responders_guard;
        let mut transport = transport.into_transport();
        let mut batch_messages = initial_messages;
        let mut send_task_set = tokio::task::JoinSet::<SendTaskResult>::new();
        let mut response_send_tasks = tokio::task::JoinSet::<()>::new();
        // Progress writes for the peer's requests. They are polled by this loop,
        // not spawned, so that none of them can reach the transport between the
        // read of a `notifications/cancelled` and its handling below.
        let mut inbound_progress = InboundProgress::default();
        let mut progress_send_tasks =
            futures::stream::FuturesUnordered::<
                std::pin::Pin<Box<dyn Future<Output = SendTaskResult> + Send>>,
            >::new();
        #[derive(Debug)]
        enum SendTaskResult {
            Request {
                id: RequestId,
                result: Result<(), DynamicTransportError>,
            },
            Notification {
                responder: Responder<Result<(), ServiceError>>,
                cancellation_param: Option<CancelledNotificationParam>,
                cancellation_permit: Option<OwnedSemaphorePermit>,
                result: Result<(), DynamicTransportError>,
            },
            /// A progress notification for a request the peer cancelled; it
            /// was not written.
            ProgressDropped {
                responder: Responder<Result<(), ServiceError>>,
                error: ServiceError,
            },
        }
        #[derive(Debug)]
        enum Event<R: ServiceRole> {
            ProxyMessage(PeerSinkMessage<R>),
            PeerMessage(RxJsonRpcMessage<R>),
            ToSink(TxJsonRpcMessage<R>),
            SendTaskResult(SendTaskResult),
            ResponseSendTaskResult(Result<(), tokio::task::JoinError>),
            Quit(QuitReason, Duration),
        }

        let mut sink_proxy_tx = Some(sink_proxy_tx);
        let mut draining: Option<(QuitReason, tokio::time::Instant)> = None;
        let quit_reason = loop {
            if draining.is_some()
                && sink_proxy_rx.is_closed()
                && sink_proxy_rx.is_empty()
                && send_task_set.is_empty()
                && response_send_tasks.is_empty()
                // Progress writes are polled only by this loop; those of a cancelled
                // request end at once, unwritten.
                && progress_send_tasks.is_empty()
            {
                break draining.take().expect("draining").0;
            }
            let evt = if let Some(m) = batch_messages.pop_front() {
                Event::PeerMessage(m)
            } else if input_ended && draining.is_none() {
                tracing::info!("input stream terminated");
                Event::Quit(QuitReason::Closed, Duration::from_secs(5))
            } else {
                tokio::select! {
                    m = sink_proxy_rx.recv(), if !sink_proxy_rx.is_closed() || !sink_proxy_rx.is_empty() => {
                        if let Some(m) = m {
                            Event::ToSink(m)
                        } else {
                            continue
                        }
                    }
                    m = transport.receive(), if draining.is_none() => {
                        if let Some(m) = m {
                            Event::PeerMessage(m)
                        } else {
                            // input stream closed
                            tracing::info!("input stream terminated");
                            Event::Quit(QuitReason::Closed, Duration::from_secs(5))
                        }
                    }
                    m = peer_rx.recv(), if !peer_rx.is_closed() => {
                        if let Some(m) = m {
                            Event::ProxyMessage(m)
                        } else {
                            continue
                        }
                    }
                    m = send_task_set.join_next(), if !send_task_set.is_empty() => {
                        let Some(result) = m else {
                            continue
                        };
                        match result {
                            Err(e) => {
                                // join error, which is serious, we should quit.
                                tracing::error!(%e, "send request task encounter a tokio join error");
                                if draining.is_some() {
                                    continue;
                                }
                                break QuitReason::JoinError(e)
                            }
                            Ok(result) => {
                                Event::SendTaskResult(result)
                            }
                        }
                    }
                    m = futures::StreamExt::next(&mut progress_send_tasks), if !progress_send_tasks.is_empty() => {
                        let Some(result) = m else {
                            continue
                        };
                        Event::SendTaskResult(result)
                    }
                    result = response_send_tasks.join_next(), if !response_send_tasks.is_empty() => {
                        Event::ResponseSendTaskResult(
                            result.expect("non-empty response send task set")
                        )
                    }
                    _ = serve_loop_ct.cancelled(), if draining.is_none() => {
                        tracing::info!("task cancelled");
                        Event::Quit(QuitReason::Cancelled, Duration::from_secs(2))
                    }
                    _ = async {
                        let (_, deadline) = draining.as_ref().expect("draining");
                        tokio::time::sleep_until(*deadline).await;
                    }, if draining.is_some() => {
                        tracing::warn!("timed out draining in-flight responses");
                        break draining.take().expect("draining").0;
                    }
                }
            };

            tracing::trace!(?evt, "new event");
            match evt {
                Event::Quit(reason, timeout) => {
                    draining = Some((reason, tokio::time::Instant::now() + timeout));
                    // Only handler clones keep the response channel open now.
                    sink_proxy_tx.take();
                    // No further input will be read, so peer requests cannot finish.
                    // Notifications and response sends still run through this loop.
                    // The requests of this side stay unanswered, so a
                    // cancellation of one of them is still sent.
                    let mut responses = local_responder_pool.lock();
                    let ended = responses.pending.drain().map(|(id, _)| id).collect::<Vec<_>>();
                    responses.unanswered.extend(ended);
                }
                Event::SendTaskResult(SendTaskResult::Request { id, result }) => {
                    if let Err(e) = result {
                        let responder = {
                            let mut responses = local_responder_pool.lock();
                            // The request failed to send and its caller is told
                            // so: it is no longer pending.
                            responses.unanswered.remove(&id);
                            responses.pending.remove(&id)
                        };
                        if let Some(responder) = responder {
                            let _ = responder.responder.send(Err(ServiceError::TransportSend(e)));
                        }
                    }
                }
                Event::SendTaskResult(SendTaskResult::Notification {
                    responder,
                    result,
                    cancellation_param,
                    cancellation_permit: _cancellation_permit,
                }) => {
                    let response = if let Err(e) = result {
                        Err(ServiceError::TransportSend(e))
                    } else {
                        Ok(())
                    };
                    let _ = responder.send(response);
                    if let Some(param) = cancellation_param
                        && let Some(request_id) = &param.request_id
                            && let Some(responder) = local_responder_pool.lock().pending.remove(request_id) {
                                tracing::info!(id = %request_id, reason = param.reason, "cancelled");
                                let _response_result = responder.responder.send(Err(ServiceError::Cancelled {
                                    reason: param.reason.clone(),
                                }));
                            }
                }
                Event::SendTaskResult(SendTaskResult::ProgressDropped { responder, error }) => {
                    let _ = responder.send(Err(error));
                }
                Event::ResponseSendTaskResult(result) => {
                    if let Err(error) = result {
                        tracing::error!(%error, "response send task failed");
                    }
                }
                // response and error
                Event::ToSink(m) => {
                    if let Some(id) = match &m {
                        JsonRpcMessage::Response(response) => Some(&response.id),
                        JsonRpcMessage::Error(error) => error.id.as_ref(),
                        _ => None,
                    } {
                        inbound_progress.finish(id);
                        let Some(ct) = local_ct_pool.remove(id) else {
                            tracing::debug!(%id, "dropping response for cancelled request");
                            continue;
                        };
                        ct.cancel();
                        let send = transport.send(m);
                        let current_span = tracing::Span::current();
                        response_send_tasks.spawn(async move {
                            let send_result = send.await;
                            if let Err(error) = send_result {
                                tracing::error!(%error, "fail to response message");
                            }
                        }.instrument(current_span));
                    }
                }
                Event::ProxyMessage(PeerSinkMessage::Request {
                    request,
                    id,
                    responder,
                    registration,
                }) => {
                    if draining.is_some() {
                        {
                            // The request ends here, unsent: no cancellation is due.
                            let mut responses = local_responder_pool.lock();
                            registration.taken.store(true, Ordering::Release);
                            responses.unanswered.remove(&id);
                        }
                        let _ = responder.send(Err(ServiceError::TransportClosed));
                        continue;
                    }
                    let is_subscription = R::is_subscription_request(&request);
                    {
                        let mut responses = local_responder_pool.lock();
                        registration.taken.store(true, Ordering::Release);
                        // Check under the same lock used by timeout cleanup. A
                        // queued request must not resurrect a timed-out responder,
                        // unless its public receiver was transferred to a live waiter.
                        if !registration.timed_out.load(Ordering::Acquire) || !responder.is_closed() {
                            responses.pending.insert(id.clone(), PendingResponse {
                                responder,
                                is_subscription,
                            });
                        }
                    }
                    let send = transport.send(JsonRpcMessage::request(request, id.clone()));
                    {
                        let id = id.clone();
                        let current_span = tracing::Span::current();
                        send_task_set.spawn(send.map(move |r| SendTaskResult::Request {
                            id,
                            result: r.map_err(DynamicTransportError::new::<T, R>),
                        }).instrument(current_span));
                    }
                }
                Event::ProxyMessage(PeerSinkMessage::Notification {
                    notification,
                    origin,
                    cancels_pending,
                    responder,
                    cancellation_permit,
                }) => {
                    // Progress for a request of the peer: nothing not yet handed to
                    // the transport is written once the peer has cancelled it.
                    if let Some(gate) = R::outbound_progress_token(&notification)
                        .and_then(|token| inbound_progress.gate(origin.as_ref(), &token).cloned())
                    {
                        if gate.closed.is_cancelled() {
                            tracing::debug!("dropping progress for cancelled request");
                            let _ = responder.send(Err(gate.dropped()));
                            continue;
                        }
                        let send = std::panic::AssertUnwindSafe(
                            transport.send(JsonRpcMessage::notification(notification)),
                        )
                        .catch_unwind();
                        let current_span = tracing::Span::current();
                        progress_send_tasks.push(Box::pin(async move {
                            let result = tokio::select! {
                                biased;
                                _ = gate.closed.cancelled() => None,
                                result = send => Some(result),
                            };
                            match result {
                                Some(Ok(result)) => SendTaskResult::Notification {
                                    responder,
                                    cancellation_param: None,
                                    cancellation_permit,
                                    result: result.map_err(DynamicTransportError::new::<T, R>),
                                },
                                Some(Err(_panic)) => {
                                    tracing::error!("progress send task panicked");
                                    SendTaskResult::ProgressDropped {
                                        responder,
                                        error: ServiceError::TransportClosed,
                                    }
                                }
                                None => {
                                    tracing::debug!("dropping progress for cancelled request");
                                    SendTaskResult::ProgressDropped {
                                        responder,
                                        error: gate.dropped(),
                                    }
                                }
                            }
                        }.instrument(current_span)));
                        continue;
                    }
                    // catch cancellation notification
                    let mut cancellation_param = None;
                    let notification = match notification.try_into() {
                        Ok::<CancelledNotification, _>(cancelled) => {
                            cancellation_param.replace(cancelled.params.clone());
                            cancelled.into()
                        }
                        Err(notification) => notification,
                    };
                    // A cancellation the SDK creates for a request of this side
                    // is handed to the transport only while that request is
                    // still pending.
                    if let Some(id) = cancels_pending
                        && !local_responder_pool.cancellation_due(&id)
                    {
                        tracing::debug!(%id, "not cancelling a request that is no longer pending");
                        let _ = responder.send(Ok(()));
                        continue;
                    }
                    let send = transport.send(JsonRpcMessage::notification(notification));
                    let current_span = tracing::Span::current();
                    send_task_set.spawn(send.map(move |result| SendTaskResult::Notification {
                        responder,
                        cancellation_param,
                        cancellation_permit,
                        result: result.map_err(DynamicTransportError::new::<T, R>),
                    }).instrument(current_span));
                }
                Event::PeerMessage(JsonRpcMessage::Request(JsonRpcRequest {
                    id,
                    mut request,
                    ..
                })) => {
                    tracing::debug!(%id, method = R::peer_request_method(&request), "received request");
                    tracing::trace!(%id, ?request, "received request payload");
                    let association = peer_request_association(&request, &local_responder_pool.lock().pending);
                    if let Err(error) = R::enforce_peer_request_association(
                        &request,
                        peer.peer_info().as_deref(),
                        association,
                    )
                    .and_then(|()| R::validate_peer_request(&request))
                    {
                        tracing::warn!(%id, message = %error.message, "rejected peer request");
                        // send directly: the sink proxy path would drop the
                        // error since the request was never registered in
                        // local_ct_pool
                        let send = transport.send(JsonRpcMessage::error(error, Some(id)));
                        let current_span = tracing::Span::current();
                        response_send_tasks.spawn(async move {
                            if let Err(error) = send.await {
                                tracing::error!(%error, "fail to send rejection error");
                            }
                        }.instrument(current_span));
                        continue;
                    }
                    {
                        let service = shared_service.clone();
                        let sink = sink_proxy_tx.as_ref().expect("not draining").clone();
                        let request_ct = serve_loop_ct.child_token();
                        let context_ct = request_ct.child_token();
                        local_ct_pool.insert(id.clone(), request_ct);
                        if let Some(token) = request.get_meta().get_progress_token() {
                            inbound_progress.insert(id.clone(), token);
                        }
                        let mut extensions = Extensions::new();
                        let mut meta = RequestMetaObject::new();
                        // avoid clone
                        // swap meta firstly, otherwise progress token will be lost
                        std::mem::swap(&mut meta, request.get_meta_mut());
                        std::mem::swap(&mut extensions, request.extensions_mut());
                        let context = RequestContext {
                            ct: context_ct,
                            id: id.clone(),
                            peer: peer.clone(),
                            meta,
                            extensions,
                        };
                        let current_span = tracing::Span::current();
                        let handler_id = id.clone();
                        let handler_version = context.meta.protocol_version();
                        spawn_service_task(async move {
                            let result = ORIGINATING_REQUEST
                                .scope(
                                    handler_id,
                                    ORIGINATING_PROTOCOL_VERSION.scope(
                                        handler_version,
                                        service.handle_request(request, context),
                                    ),
                                )
                                .await;
                            let response = match result {
                                Ok(result) => {
                                    tracing::debug!(%id, "response message");
                                    tracing::trace!(%id, ?result, "response message payload");
                                    JsonRpcMessage::response(result, id)
                                }
                                Err(error) => {
                                    tracing::warn!(%id, ?error, "response error");
                                    JsonRpcMessage::error(error, Some(id))
                                }
                            };
                            let _send_result = sink.send(response).await;
                        }.instrument(current_span));
                    }
                }
                Event::PeerMessage(JsonRpcMessage::Notification(JsonRpcNotification {
                    notification,
                    ..
                })) => {
                    tracing::debug!(method = R::peer_notification_method(&notification), "received notification");
                    tracing::trace!(?notification, "received notification payload");
                    R::invalidate_response_cache(&peer, &notification).await;
                    let subscription_id =
                        if let Some(cancelled) = R::peer_cancelled_params(&notification) {
                            let request_id = cancelled.request_id.clone();
                            // Modern servers cancel listen requests; legacy peers cancel
                            // requests they originated, even when both directions share an ID.
                            if R::peer_cancels_subscriptions(&peer) {
                                if let Some(request_id) = request_id.as_ref() {
                                    let mut responses = local_responder_pool.lock();
                                    if responses.pending.get(request_id)
                                        .is_some_and(|pending| pending.is_subscription)
                                        && let Some(pending) = responses.pending.remove(request_id)
                                    {
                                        let _ = pending.responder.send(Err(ServiceError::Cancelled {
                                            reason: cancelled.reason.clone(),
                                        }));
                                    } else {
                                        tracing::debug!(%request_id, "ignoring cancellation of unknown subscription");
                                        continue;
                                    }
                                }
                                request_id
                            } else {
                                if let Some(request_id) = request_id.as_ref()
                                    && let Some(ct) = local_ct_pool.remove(request_id)
                                {
                                    tracing::info!(id = %request_id, reason = cancelled.reason, "cancelled");
                                    inbound_progress.cancel(request_id, cancelled.reason.clone());
                                    ct.cancel();
                                }
                                None
                            }
                        } else {
                            notification.get_meta().subscription_id()
                        };
                    if let Some(subscription_id) = subscription_id
                        && let Some((sender, capacity)) =
                            peer.subscription_sender(&subscription_id)
                    {
                        match sender.try_send(notification) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                tracing::warn!(
                                    id = %subscription_id,
                                    capacity,
                                    "subscription notification buffer full"
                                );
                                peer.unregister_subscription(&subscription_id);
                                let reason = Some("subscription notification buffer full".to_owned());
                                let mut responses = local_responder_pool.lock();
                                let lagged = if R::IS_CLIENT {
                                    responses.pending.remove(&subscription_id)
                                } else {
                                    None
                                };
                                let queued = peer.try_cancel_request(subscription_id.clone(), reason);
                                if let Some(responder) = lagged {
                                    let _ = responder.responder
                                        .send(Err(ServiceError::SubscriptionLagged { capacity }));
                                    // The request has lost its waiter while still
                                    // pending: the queued cancellation stays due.
                                    if queued {
                                        responses.mark_unanswered(subscription_id);
                                    }
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                peer.unregister_subscription(&subscription_id);
                                peer.try_cancel_request(
                                    subscription_id,
                                    Some("subscription notification receiver closed".to_owned()),
                                );
                            }
                        }
                        continue;
                    }
                    let mut notification = notification;
                    if let Some(progress_token) = notification.progress_token() {
                        peer.notify_progress_timeout_watcher(progress_token).await;
                    }
                    {
                        let service = shared_service.clone();
                        let mut extensions = Extensions::new();
                        let mut meta = NotificationMetaObject::new();
                        // avoid clone
                        std::mem::swap(&mut extensions, notification.extensions_mut());
                        std::mem::swap(&mut meta, notification.get_meta_mut());
                        let context = NotificationContext {
                            peer: peer.clone(),
                            meta,
                            extensions,
                        };
                        let current_span = tracing::Span::current();
                        spawn_service_task(async move {
                            let result = service.handle_notification(notification, context).await;
                            if let Err(error) = result {
                                tracing::warn!(%error, "Error sending notification");
                            }
                        }.instrument(current_span));
                    }
                }
                Event::PeerMessage(JsonRpcMessage::Response(JsonRpcResponse {
                    result,
                    id,
                    ..
                })) => {
                    if let Some(responder) = local_responder_pool.settle(&id) {
                        let response_result = responder.responder.send(Ok(result));
                        if let Err(_error) = response_result {
                            tracing::warn!(%id, "Error sending response");
                        }
                    }
                }
                Event::PeerMessage(JsonRpcMessage::Error(JsonRpcError { error, id, .. })) => {
                    let Some(id) = id else {
                        // MCP error responses without an id (e.g. Parse error / Invalid Request)
                        // can't be routed back to a pending request — log and drop.
                        tracing::debug!(?error, "received id-less peer error");
                        continue;
                    };
                    if let Some(responder) = local_responder_pool.settle(&id) {
                        let service_error = if error.is_transport_closed() {
                            ServiceError::TransportClosed
                        } else if let Some(max_line_length) = error.oversized_message_limit() {
                            ServiceError::ResponseTooLarge { max_line_length }
                        } else {
                            ServiceError::McpError(error)
                        };
                        let _response_result = responder.responder.send(Err(service_error));
                        if let Err(_error) = _response_result {
                            tracing::warn!(%id, "Error sending response");
                        }
                    }
                }
            }
        };

        // A progress write left unfinished (the drain timed out) must not hold the
        // transport's writer while it closes.
        drop(progress_send_tasks);

        // After the bounded response drain, cancel any handlers still running.
        // EOF does not cancel the externally supplied service token.
        serve_loop_ct.cancel();
        drop(peer_rx);
        // A pending send may hold the transport's writer lock. Abort and join
        // those tasks before closing, especially when the drain timed out.
        send_task_set.shutdown().await;
        response_send_tasks.shutdown().await;

        let sink_close_result = transport.close().await;
        if let Err(e) = sink_close_result {
            tracing::error!(%e, "fail to close sink");
        }
        tracing::info!(?quit_reason, "serve finished");
        quit_reason
    }.instrument(current_span));
    RunningService {
        service,
        peer: peer_return,
        handle: Some(handle),
        cancellation_token: ct.clone(),
        dg: ct.drop_guard(),
    }
}

#[cfg(test)]
mod inbound_progress_tests {
    use super::*;

    fn token(name: &str) -> ProgressToken {
        ProgressToken(NumberOrString::String(name.into()))
    }

    fn id(n: i64) -> RequestId {
        RequestId::Number(n)
    }

    /// Cancels and finishes request `n`, which names `name`.
    fn cancelled_request(progress: &mut InboundProgress, n: i64, name: &str) {
        progress.insert(id(n), token(name));
        progress.cancel(&id(n), None);
        progress.finish(&id(n));
    }

    /// Whether progress for `name`, sent from the handler of `origin` (or from
    /// outside any handler), is held back.
    fn closed_for(progress: &InboundProgress, origin: Option<i64>, name: &str) -> bool {
        progress
            .gate(origin.map(id).as_ref(), &token(name))
            .is_some_and(|gate| gate.closed.is_cancelled())
    }

    fn closed(progress: &InboundProgress, name: &str) -> bool {
        closed_for(progress, None, name)
    }

    #[test]
    fn cancelled_requests_are_kept_up_to_the_capacity() {
        let mut progress = InboundProgress::with_capacity(2);
        cancelled_request(&mut progress, 1, "a");
        cancelled_request(&mut progress, 2, "b");
        assert!(closed(&progress, "a") && closed(&progress, "b"));
        cancelled_request(&mut progress, 3, "c");
        assert!(
            progress.gate(None, &token("a")).is_none(),
            "oldest is forgotten"
        );
        assert!(closed(&progress, "b") && closed(&progress, "c"));
    }

    /// A token cancelled, reused and cancelled again is the newest kept one:
    /// its earlier entry must not evict it.
    #[test]
    fn reused_cancelled_token_is_not_evicted_by_its_earlier_entry() {
        let mut progress = InboundProgress::with_capacity(2);
        cancelled_request(&mut progress, 1, "a");
        cancelled_request(&mut progress, 2, "b");
        cancelled_request(&mut progress, 3, "a");
        assert!(closed(&progress, "a"), "the newest cancellation is kept");
        assert!(closed(&progress, "b"));
        cancelled_request(&mut progress, 4, "c");
        assert!(closed(&progress, "a"), "the newest cancellation is kept");
        assert!(
            progress.gate(None, &token("b")).is_none(),
            "oldest is forgotten"
        );
        assert!(closed(&progress, "c"));
    }

    #[test]
    fn reused_token_gets_an_open_gate() {
        let mut progress = InboundProgress::with_capacity(2);
        cancelled_request(&mut progress, 1, "a");
        progress.insert(id(2), token("a"));
        assert!(!closed(&progress, "a"));
        progress.finish(&id(2));
        assert!(progress.gate(None, &token("a")).is_none());
        assert!(progress.cancelled.is_empty());
    }

    /// Request 1 is cancelled but its handler keeps running; request 2 names
    /// the same token. Each request's own progress has its own gate; progress
    /// sent outside a handler goes with the newest request.
    #[test]
    fn token_reused_while_a_cancelled_request_runs() {
        let mut progress = InboundProgress::with_capacity(2);
        progress.insert(id(1), token("a"));
        progress.cancel(&id(1), None);
        progress.insert(id(2), token("a"));
        assert!(closed_for(&progress, Some(1), "a"));
        assert!(!closed_for(&progress, Some(2), "a"));
        assert!(!closed(&progress, "a"), "the newest request is open");
        progress.finish(&id(2));
        assert!(closed(&progress, "a"), "only the cancelled one is left");
        progress.finish(&id(1));
        assert!(closed(&progress, "a"), "kept after its handler finished");
    }

    /// Progress for another request's token, sent from a handler, goes with
    /// the request that named the token.
    #[test]
    fn progress_for_another_token_follows_that_token() {
        let mut progress = InboundProgress::with_capacity(2);
        progress.insert(id(1), token("a"));
        progress.insert(id(2), token("b"));
        progress.cancel(&id(2), None);
        assert!(closed_for(&progress, Some(1), "b"));
        assert!(!closed_for(&progress, Some(2), "a"));
    }
}

#[cfg(all(test, feature = "server"))]
mod sep2260_marker_tests {
    use std::sync::Arc;

    use super::*;
    use crate::model::{PingRequest, RequestId, ServerRequest};

    fn ping() -> ServerRequest {
        ServerRequest::PingRequest(PingRequest {
            method: Default::default(),
            extensions: Default::default(),
        })
    }

    async fn send_and_capture(scope: Option<RequestId>) -> <RoleServer as ServiceRole>::Req {
        // peer_info None keeps enforcement non-strict; only the sink message matters.
        let (peer, mut rx) =
            Peer::<RoleServer>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let send = peer.send_request_with_option(ping(), PeerRequestOptions::no_options());
        let _handle = match scope {
            Some(id) => ORIGINATING_REQUEST.scope(id, send).await.unwrap(),
            None => send.await.unwrap(),
        };
        let PeerSinkMessage::Request { request, .. } = rx.recv().await.expect("sink message")
        else {
            panic!("expected a request sink message");
        };
        request
    }

    #[tokio::test]
    async fn outbound_request_carries_originating_id_when_in_scope() {
        let request = send_and_capture(Some(RequestId::Number(7))).await;
        let marker = request
            .extensions()
            .get::<OriginatingRequestId>()
            .expect("marker attached");
        assert_eq!(marker.0, RequestId::Number(7));
    }

    #[tokio::test]
    async fn outbound_request_has_no_marker_outside_scope() {
        let request = send_and_capture(None).await;
        assert!(request.extensions().get::<OriginatingRequestId>().is_none());
    }

    #[test]
    #[expect(
        deprecated,
        reason = "Sampling is deprecated by SEP-2577 but remains the canonical restricted request"
    )]
    fn peer_request_association_maps_stream_origin() {
        use std::collections::HashMap;

        use crate::model::{
            CreateMessageRequest, CreateMessageRequestParams, SamplingMessage, ServerRequest,
        };

        fn sampling(origin: Option<InboundStreamOrigin>) -> ServerRequest {
            let mut request = CreateMessageRequest::new(CreateMessageRequestParams::new(
                vec![SamplingMessage::user_text("hi")],
                16,
            ));
            if let Some(origin) = origin {
                request.extensions.insert(origin);
            }
            ServerRequest::CreateMessageRequest(request)
        }

        let empty: HashMap<RequestId, ()> = HashMap::new();
        let in_flight: HashMap<RequestId, ()> = HashMap::from([(RequestId::Number(7), ())]);

        // No marker (stdio): coarse signal.
        assert_eq!(
            peer_request_association(&sampling(None), &in_flight),
            PeerRequestAssociation::Unknown {
                has_pending_outbound_request: true
            }
        );
        assert_eq!(
            peer_request_association(&sampling(None), &empty),
            PeerRequestAssociation::Unknown {
                has_pending_outbound_request: false
            }
        );
        // Standalone GET stream: unassociated even with requests in flight.
        assert_eq!(
            peer_request_association(
                &sampling(Some(InboundStreamOrigin::Unassociated)),
                &in_flight
            ),
            PeerRequestAssociation::Unassociated
        );
        // Originating POST stream of an in-flight request: associated.
        assert_eq!(
            peer_request_association(
                &sampling(Some(InboundStreamOrigin::OutboundRequest(
                    RequestId::Number(7)
                ))),
                &in_flight
            ),
            PeerRequestAssociation::Associated
        );
        // Stream of a request that is no longer in flight: unassociated.
        assert_eq!(
            peer_request_association(
                &sampling(Some(InboundStreamOrigin::OutboundRequest(
                    RequestId::Number(8)
                ))),
                &in_flight
            ),
            PeerRequestAssociation::Unassociated
        );
    }
}

#[cfg(test)]
mod cancellation_due_tests {
    use super::*;

    type State = PeerState<(), ()>;

    fn waiter() -> PendingResponse<()> {
        let (responder, _receiver) = tokio::sync::oneshot::channel();
        PendingResponse {
            responder,
            is_subscription: false,
        }
    }

    fn lose_waiter_while_pending(state: &State, id: &RequestId) {
        state.lock().mark_unanswered(id.clone());
    }

    #[test]
    fn due_while_the_request_has_a_waiter() {
        let state = State::new();
        let id = RequestId::Number(1);
        assert!(!state.cancellation_due(&id));
        state.lock().pending.insert(id.clone(), waiter());
        assert!(state.cancellation_due(&id));
    }

    #[test]
    fn due_once_after_the_request_lost_its_waiter() {
        let state = State::new();
        let id = RequestId::Number(1);
        lose_waiter_while_pending(&state, &id);
        assert!(state.cancellation_due(&id));
        assert!(!state.cancellation_due(&id));
    }

    #[test]
    fn nothing_is_marked_after_the_service_loop_ended() {
        let state = Arc::new(State::new());
        let id = RequestId::Number(1);
        lose_waiter_while_pending(&state, &id);
        drop(PendingResponsesGuard(state.clone()));
        assert!(!state.cancellation_due(&id));
        lose_waiter_while_pending(&state, &id);
        assert!(!state.cancellation_due(&id));
    }

    #[test]
    fn not_due_after_a_response_was_read() {
        let id = RequestId::Number(1);
        // A response may carry a numeric id as a string.
        for response_id in [id.clone(), RequestId::String("1".into())] {
            let state = State::new();
            lose_waiter_while_pending(&state, &id);
            assert!(state.settle(&response_id).is_none());
            assert!(!state.cancellation_due(&id));

            state.lock().pending.insert(id.clone(), waiter());
            assert!(state.settle(&response_id).is_some());
            assert!(!state.cancellation_due(&id));
        }
    }
}

#[cfg(all(test, feature = "server"))]
mod request_timeout_tests {
    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;

    struct TestServer;
    impl crate::ServerHandler for TestServer {}

    #[tokio::test(start_paused = true)]
    async fn timeout_does_not_wait_for_outbound_capacity() {
        let (peer, mut outbound) =
            Peer::<RoleServer>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let handle = peer
            .send_request_with_option(
                crate::model::ServerRequest::PingRequest(Default::default()),
                PeerRequestOptions::with_timeout(Duration::from_millis(5))
                    .reset_timeout_on_progress(),
            )
            .await
            .unwrap();
        let token = handle.progress_token.clone();
        // Keep the request pending and reserve all capacity, as concurrent senders can.
        let _request = outbound.recv().await.unwrap();
        let _permits = peer
            .tx
            .reserve_many(Peer::<RoleServer>::CLIENT_CHANNEL_BUFFER_SIZE)
            .await
            .unwrap();

        let result =
            tokio::time::timeout(Duration::from_millis(200), handle.await_response()).await;
        assert!(matches!(result, Ok(Err(ServiceError::Timeout { .. }))));
        assert!(
            !peer
                .progress_timeout_watchers
                .read()
                .await
                .contains_key(&token)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_keeps_a_cancellation_due_only_when_it_is_queued() {
        for queue_full in [false, true] {
            let (peer, mut outbound) =
                Peer::<RoleServer>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
            let handle = peer
                .send_request_with_option(
                    crate::model::ServerRequest::PingRequest(Default::default()),
                    PeerRequestOptions::with_timeout(Duration::from_millis(5)),
                )
                .await
                .unwrap();
            let id = handle.id.clone();
            // Keep the request pending.
            let _request = outbound.recv().await.unwrap();
            let _permits = if queue_full {
                Some(
                    peer.tx
                        .reserve_many(Peer::<RoleServer>::CLIENT_CHANNEL_BUFFER_SIZE)
                        .await
                        .unwrap(),
                )
            } else {
                None
            };

            let result = handle.await_response().await;
            assert!(matches!(result, Err(ServiceError::Timeout { .. })));
            assert_eq!(peer.state.cancellation_due(&id), !queue_full);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_after_the_service_loop_ended_marks_nothing() {
        let (peer, outbound) =
            Peer::<RoleServer>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let handle = peer
            .send_request_with_option(
                crate::model::ServerRequest::PingRequest(Default::default()),
                PeerRequestOptions::with_timeout(Duration::from_millis(5)),
            )
            .await
            .unwrap();
        let id = handle.id.clone();
        // The loop ends by unwinding: its queue, still holding the request,
        // is dropped only after its guard.
        drop(PendingResponsesGuard(peer.state.clone()));

        let result = handle.await_response().await;
        assert!(matches!(result, Err(ServiceError::Timeout { .. })));
        assert!(!peer.state.cancellation_due(&id));
        drop(outbound);
    }

    #[test]
    fn dropping_a_service_task_before_it_runs_clears_its_requests() {
        // Nothing drives the runtime and the local set of the service task.
        let service_runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let service_tasks = tokio::task::LocalSet::new();
        let (io, _remote) = tokio::io::duplex(4096);
        let running = {
            let _runtime = service_runtime.enter();
            let _tasks = service_tasks.enter();
            serve_directly::<RoleServer, _, _, _, _>(TestServer, io, None)
        };
        let peer = running.peer().clone();

        let callers = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let id = callers.block_on(async {
            let handle = peer
                .send_request_with_option(
                    crate::model::ServerRequest::PingRequest(Default::default()),
                    PeerRequestOptions::with_timeout(Duration::from_millis(5)),
                )
                .await
                .unwrap();
            let id = handle.id.clone();
            let result = handle.await_response().await;
            assert!(matches!(result, Err(ServiceError::Timeout { .. })));
            id
        });
        // The timeout queued its cancellation and marked the request.
        assert!(peer.state.lock().unanswered.contains(&id));

        drop(service_tasks);
        drop(service_runtime);
        assert!(peer.state.lock().ended);
        assert!(peer.state.lock().pending.is_empty());
        assert!(peer.state.lock().unanswered.is_empty());
        drop(running);
    }

    #[cfg(feature = "client")]
    #[tokio::test]
    async fn closed_response_cleans_up_subscription() {
        use crate::model::{SubscriptionsListenRequest, SubscriptionsListenRequestParams};

        for options in [
            PeerRequestOptions::no_options(),
            PeerRequestOptions::with_timeout(Duration::from_secs(1)),
            PeerRequestOptions::with_timeout(Duration::from_secs(1)).reset_timeout_on_progress(),
            PeerRequestOptions::no_options().with_max_total_timeout(Duration::from_secs(1)),
        ] {
            let (peer, mut outbound) =
                Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
            let request = SubscriptionsListenRequest::new(SubscriptionsListenRequestParams::new(
                Default::default(),
            ));
            let (handle, _notifications) = peer
                .send_subscription_request(request.into(), options, 1)
                .await
                .unwrap();
            let id = handle.id.clone();
            let token = handle.progress_token.clone();
            drop(outbound.recv().await.unwrap());

            assert!(matches!(
                handle.await_response().await,
                Err(ServiceError::TransportClosed)
            ));
            assert!(peer.subscription_sender(&id).is_none());
            assert!(
                !peer
                    .progress_timeout_watchers
                    .read()
                    .await
                    .contains_key(&token)
            );
        }
    }
    #[cfg(feature = "client")]
    #[tokio::test(start_paused = true)]
    async fn closed_response_preserves_retargeted_registrations() {
        use crate::model::{SubscriptionsListenRequest, SubscriptionsListenRequestParams};

        tokio::task::LocalSet::new()
            .run_until(async {
                for target in ["peer", "id", "token", "missing-token", "removed-token"] {
                    for options in [
                        PeerRequestOptions::no_options(),
                        PeerRequestOptions::with_timeout(Duration::from_secs(1)),
                        PeerRequestOptions::with_timeout(Duration::from_secs(1))
                            .reset_timeout_on_progress(),
                        PeerRequestOptions::no_options()
                            .with_max_total_timeout(Duration::from_secs(1)),
                    ] {
                        let (peer, mut outbound) = Peer::<RoleClient>::new(
                            Arc::new(AtomicU32RequestIdProvider::default()),
                            None,
                        );
                        let (other, mut other_outbound) = Peer::<RoleClient>::new(
                            Arc::new(AtomicU32RequestIdProvider::default()),
                            None,
                        );
                        let request = || {
                            SubscriptionsListenRequest::new(SubscriptionsListenRequestParams::new(
                                Default::default(),
                            ))
                        };
                        let progress_options = || {
                            PeerRequestOptions::with_timeout(Duration::from_millis(20))
                                .reset_timeout_on_progress()
                        };
                        let mut first = peer
                            .send_request_with_option(
                                crate::model::ClientRequest::PingRequest(Default::default()),
                                progress_options(),
                            )
                            .await
                            .unwrap();
                        // Close only the original response sender, before its timeout.
                        drop(outbound.recv().await.unwrap());
                        let (destination, queue) = if target == "peer" {
                            (&other, &mut other_outbound)
                        } else {
                            (&peer, &mut outbound)
                        };
                        let (second, mut notifications) = destination
                            .send_subscription_request(request().into(), progress_options(), 1)
                            .await
                            .unwrap();
                        let PeerSinkMessage::Request { responder, .. } =
                            queue.recv().await.unwrap()
                        else {
                            panic!("expected a request");
                        };
                        let id = second.id.clone();
                        let token = second.progress_token.clone();
                        first.options = options;
                        if target == "removed-token" {
                            peer.progress_timeout_watchers
                                .write()
                                .await
                                .remove(&first.progress_token);
                        }
                        if target == "peer" {
                            first.peer = other.clone();
                        }
                        if matches!(target, "peer" | "id") {
                            first.id = id.clone();
                        }
                        if target != "id" {
                            first.progress_token = if target == "missing-token" {
                                ProgressToken(NumberOrString::String("missing".into()))
                            } else {
                                token.clone()
                            };
                        }
                        assert!(matches!(
                            first.await_response().await,
                            Err(ServiceError::TransportClosed)
                        ));
                        assert!(
                            !notifications.is_closed(),
                            "closed response removed another subscription ({target})"
                        );
                        assert!(
                            destination
                                .progress_timeout_watchers
                                .read()
                                .await
                                .contains_key(&token),
                            "closed response removed another progress watcher ({target})"
                        );
                        destination
                            .subscription_sender(&id)
                            .unwrap()
                            .0
                            .try_send(
                                crate::model::ServerNotification::ToolListChangedNotification(
                                    Default::default(),
                                ),
                            )
                            .unwrap();
                        assert!(notifications.recv().await.is_some());

                        let waiter = tokio::task::spawn_local(second.await_response());
                        tokio::task::yield_now().await;
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        destination.notify_progress_timeout_watcher(&token).await;
                        tokio::task::yield_now().await;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        assert!(
                            !waiter.is_finished(),
                            "retargeted cleanup prevented the other timeout from resetting"
                        );
                        responder
                            .send(Ok(crate::model::ServerResult::EmptyResult(
                                crate::model::EmptyObject {},
                            )))
                            .unwrap();
                        assert!(waiter.await.unwrap().is_ok());
                    }
                }
            })
            .await;
    }

    #[cfg(feature = "client")]
    #[tokio::test(start_paused = true)]
    async fn retargeted_waiter_does_not_keep_original_subscriptions_alive() {
        use crate::model::{SubscriptionsListenRequest, SubscriptionsListenRequestParams};

        let (peer, mut outbound) =
            Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let request = SubscriptionsListenRequest::new(SubscriptionsListenRequestParams::new(
            Default::default(),
        ));
        let (mut handle, mut notifications) = peer
            .send_subscription_request(
                request.into(),
                PeerRequestOptions::with_timeout(Duration::from_millis(5)),
                1,
            )
            .await
            .unwrap();
        let (other, _other_outbound) =
            Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        handle.peer = other;
        let (_sender, receiver) = tokio::sync::oneshot::channel();
        handle.rx = receiver;
        drop(outbound.recv().await.unwrap());
        drop(outbound);
        drop(peer);

        // The remaining waiter must not keep the original subscription sender
        // alive after the original peer and its outbound queue are gone.
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(200), notifications.recv()).await,
            Ok(None)
        ));
        assert!(matches!(
            handle.await_response().await,
            Err(ServiceError::Timeout { .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_cleanup_does_not_depend_on_cancellation_delivery() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for initially_untimed in [false, true] {
                    for queued in [false, true] {
                        for blocked in ["none", "limit", "full", "closed"] {
                            // Closing a running service already clears all responders; the
                            // closed-queue case instead expires before the service starts.
                            if !queued && blocked == "closed" {
                                continue;
                            }
                            let (peer, outbound) = Peer::<RoleServer>::new(
                                Arc::new(AtomicU32RequestIdProvider::default()),
                                None,
                            );
                            let mut outbound = Some(outbound);
                            let mut handle = peer
                                .send_request_with_option(
                                    crate::model::ServerRequest::PingRequest(Default::default()),
                                    if initially_untimed {
                                        PeerRequestOptions::no_options()
                                    } else {
                                        PeerRequestOptions::with_timeout(Duration::from_millis(5))
                                            .reset_timeout_on_progress()
                                    },
                                )
                                .await
                                .unwrap();
                            handle.options =
                                PeerRequestOptions::with_timeout(Duration::from_millis(5))
                                    .reset_timeout_on_progress();
                            let token = handle.progress_token.clone();
                            let id = handle.id.clone();
                            // Public handle fields may be changed; cleanup belongs to the
                            // original registration, not the notification's destination ID.
                            handle.id = RequestId::Number(9000);
                            let (io, remote) = tokio::io::duplex(65536);
                            let mut remote = BufReader::new(remote);
                            let mut io = Some(io);
                            let mut running = None;
                            if !queued {
                                running = Some(serve_inner(
                                    TestServer,
                                    io.take().unwrap().into_transport(),
                                    peer.clone(),
                                    outbound.take().unwrap(),
                                    Default::default(),
                                    false,
                                    CancellationToken::new(),
                                ));
                                let mut line = String::new();
                                remote.read_line(&mut line).await.unwrap();
                                assert!(peer.state.lock().pending.contains_key(&id));
                            }
                            let _limit = if blocked == "limit" {
                                Some(
                                    peer.state
                                        .timeout_cancellation_semaphore
                                        .get_or_init(|| {
                                            Arc::new(Semaphore::new(
                                                Peer::<RoleServer>::CLIENT_CHANNEL_BUFFER_SIZE,
                                            ))
                                        })
                                        .clone()
                                        .try_acquire_many_owned(
                                            Peer::<RoleServer>::CLIENT_CHANNEL_BUFFER_SIZE as u32,
                                        )
                                        .unwrap(),
                                )
                            } else {
                                None
                            };
                            let capacity = if blocked == "full" {
                                Some(peer.tx.reserve_many(peer.tx.capacity()).await.unwrap())
                            } else {
                                None
                            };
                            if blocked == "closed" {
                                outbound.as_mut().unwrap().close();
                            }
                            assert!(matches!(
                                handle.await_response().await,
                                Err(ServiceError::Timeout { .. })
                            ));
                            assert!(
                                peer.state.lock().pending.is_empty(),
                                "timeout retained its responder"
                            );
                            assert!(
                                !peer
                                    .progress_timeout_watchers
                                    .read()
                                    .await
                                    .contains_key(&token)
                            );
                            drop(capacity);
                            if queued && blocked != "closed" {
                                running = Some(serve_inner(
                                    TestServer,
                                    io.take().unwrap().into_transport(),
                                    peer.clone(),
                                    outbound.take().unwrap(),
                                    Default::default(),
                                    false,
                                    CancellationToken::new(),
                                ));
                                let mut line = String::new();
                                remote.read_line(&mut line).await.unwrap();
                                assert!(
                                    peer.state.lock().pending.is_empty(),
                                    "queued request resurrected its responder"
                                );
                            }
                            if let Some(running) = running {
                                running.cancel().await.unwrap();
                            }
                        }
                    }
                }
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn service_shutdown_releases_shared_responders() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (io, remote) = tokio::io::duplex(4096);
                let running = serve_directly::<RoleServer, _, _, _, _>(TestServer, io, None);
                let peer = running.peer().clone();
                let handle = peer
                    .send_request_with_option(
                        crate::model::ServerRequest::PingRequest(Default::default()),
                        PeerRequestOptions::no_options(),
                    )
                    .await
                    .unwrap();
                let mut remote = BufReader::new(remote);
                remote.read_line(&mut String::new()).await.unwrap();
                assert_eq!(peer.state.lock().pending.len(), 1);
                running.cancel().await.unwrap();
                assert!(matches!(
                    handle.await_response().await,
                    Err(ServiceError::TransportClosed)
                ));
                let responses = peer.state.lock();
                assert!(responses.pending.is_empty());
                assert_eq!(responses.pending.capacity(), 0);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_preserves_a_transferred_queued_receiver() {
        tokio::task::LocalSet::new()
            .run_until(async {
                use tokio::io::AsyncWriteExt;

                let (peer, outbound) =
                    Peer::<RoleServer>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
                let mut handle = peer
                    .send_request_with_option(
                        crate::model::ServerRequest::PingRequest(Default::default()),
                        PeerRequestOptions::with_timeout(Duration::from_millis(5)),
                    )
                    .await
                    .unwrap();
                let id = handle.id.clone();
                let (_sender, replacement) = tokio::sync::oneshot::channel();
                let receiver = std::mem::replace(&mut handle.rx, replacement);
                handle.id = RequestId::Number(9000);
                let waiter = tokio::task::spawn_local(handle.await_response());
                // Expire the wait before the service registers the original request.
                tokio::time::sleep(Duration::from_millis(10)).await;
                let (io, remote) = tokio::io::duplex(4096);
                let running = serve_inner(
                    TestServer,
                    io.into_transport(),
                    peer,
                    outbound,
                    Default::default(),
                    false,
                    CancellationToken::new(),
                );
                let mut remote = BufReader::new(remote);
                remote.read_line(&mut String::new()).await.unwrap();
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(5), waiter).await,
                    Ok(Ok(Err(ServiceError::Timeout { .. })))
                ));
                let response = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}});
                remote
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
                let result = tokio::time::timeout(Duration::from_secs(5), receiver).await;
                assert!(
                    matches!(result, Ok(Ok(Ok(_)))),
                    "timeout discarded a transferred queued receiver: {result:?}"
                );
                running.cancel().await.unwrap();
            })
            .await;
    }
}
