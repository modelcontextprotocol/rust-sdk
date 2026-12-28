// Sampling/Roots/Logging are SEP-2577-deprecated; internal references are expected.
#![expect(deprecated)]
pub(super) mod cache;

use std::{
    borrow::Cow,
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};

use cache::CacheGeneration;
pub use cache::{ClientCacheConfig, MAX_CLIENT_CACHE_TTL};
use serde::de::DeserializeOwned;
use thiserror::Error;

use super::*;
use crate::{
    model::{
        ArgumentInfo, CacheScope, CallToolRequest, CallToolRequestParams, CallToolResponse,
        CallToolResult, CancelTaskParams, CancelTaskRequest, CancelledNotification,
        CancelledNotificationParam, ClientConfig, ClientJsonRpcMessage, ClientNotification,
        ClientRequest, ClientResult, CompleteRequest, CompleteRequestParams, CompleteResult,
        CompletionContext, CompletionInfo, ConstString, CreateMessageRequestMethod,
        DEFAULT_LIST_ALL_MAX_PAGES, DEFAULT_MRTR_MAX_ROUNDS, DiscoverRequest,
        DiscoverRequestMethod, DiscoverRequestParams, DiscoverResult,
        ElicitationCreateRequestMethod, ErrorCode, ErrorData, GetExtensions, GetMeta,
        GetPromptRequest, GetPromptRequestParams, GetPromptResponse, GetPromptResult,
        GetSkillRequest, GetSkillRequestMethod, GetSkillRequestParams, GetSkillResult,
        GetTaskParams, GetTaskRequest, GetTaskResult, InitializeRequest, InitializeRequestParams,
        InitializeResult, InitializeResultMethod, InitializedNotification, InputRequest,
        InputRequiredResult, InputResponses, JsonRpcResponse, ListPromptsRequest,
        ListPromptsRequestMethod, ListPromptsResult, ListResourceTemplatesRequest,
        ListResourceTemplatesRequestMethod, ListResourceTemplatesResult, ListResourcesRequest,
        ListResourcesRequestMethod, ListResourcesResult, ListRootsRequestMethod, ListSkillsRequest,
        ListSkillsRequestMethod, ListSkillsResult, ListToolsRequest, ListToolsRequestMethod,
        ListToolsResult, MetaObject, NumberOrString, PaginatedRequestParams, PaginatedResult,
        PingRequestMethod, ProgressNotification, ProgressNotificationParam, ProtocolVersion,
        ReadResourceDirectoryRequest, ReadResourceDirectoryRequestMethod,
        ReadResourceDirectoryRequestParams, ReadResourceDirectoryResult, ReadResourceRequest,
        ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Reference, RequestId,
        RequestMetaObject, RootsListChangedNotification, ServerJsonRpcMessage, ServerNotification,
        ServerPeerInfo, ServerRequest, ServerResult, SetLevelRequest, SetLevelRequestParams,
        SubscribeRequest, SubscribeRequestParams, SubscriptionFilter, SubscriptionsListenRequest,
        SubscriptionsListenRequestParams, SubscriptionsListenResult, UnsubscribeRequest,
        UnsubscribeRequestParams, UpdateTaskParams, UpdateTaskRequest,
    },
    transport::DynamicTransportError,
};

/// Recover the error discarded by the untagged result enum using the type
/// expected by this call. Only the fallback variant still has the original JSON.
fn typed_result_decode_error<T: DeserializeOwned>(
    result: &ServerResult,
) -> Option<(String, serde_json::Error)> {
    let ServerResult::CustomResult(custom) = result else {
        return None;
    };
    let error = serde_path_to_error::deserialize::<_, T>(&custom.0).err()?;
    let path = error.path();
    let path = if path.iter().next().is_none() {
        String::new()
    } else {
        path.to_string()
    };
    Some((path, error.into_inner()))
}

fn unexpected_typed_result<T: DeserializeOwned>(
    method: &'static str,
    result: ServerResult,
) -> ServiceError {
    match typed_result_decode_error::<T>(&result) {
        Some((path, source)) => ServiceError::ResponseDecode {
            method,
            path,
            source,
        },
        None => ServiceError::UnexpectedResponse,
    }
}

/// Recovers a `tools/call` reply that omits `content`, which the untagged
/// [`ServerResult`] decodes as one of these other variants.
fn contentless_call_tool_result(result: ServerResult) -> Option<CallToolResult> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct MetaOnly {
        #[serde(rename = "_meta")]
        meta: MetaObject,
    }

    let (result_type, meta) = match result {
        ServerResult::EmptyResult(_) => (None, None),
        ServerResult::TaskAckResult(ack) => (Some(ack.result_type), ack.meta),
        ServerResult::CustomResult(custom) => {
            let MetaOnly { meta } = serde_json::from_value(custom.0).ok()?;
            (None, Some(meta))
        }
        _ => return None,
    };
    Some(CallToolResult {
        result_type,
        meta,
        ..Default::default()
    })
}

/// Whether `result` is a spec `EmptyResult`. One may carry `_meta` or
/// `resultType`, and then decodes as the same variants a contentless
/// `tools/call` reply does.
fn is_empty_result(result: ServerResult) -> bool {
    contentless_call_tool_result(result).is_some()
}

/// It represents the error that may occur when serving the client.
///
/// if you want to handle the error, you can use `serve_client_with_ct` or `serve_client` with `Result<RunningService<RoleClient, S>, ClientError>`
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ClientInitializeError {
    #[error("expect initialized response, but received: {0:?}")]
    ExpectedInitResponse(Option<ServerJsonRpcMessage>),

    #[error("expect initialized result, but received: {0:?}")]
    ExpectedInitResult(Option<ServerResult>),

    /// A fallback `CustomResult` could not be decoded as the expected startup result.
    /// A result already decoded as a different known variant yields `ExpectedInitResult`.
    #[error("invalid {method} result{}{path}: {source}", if path.is_empty() { "" } else { " at " })]
    ResponseDecode {
        method: &'static str,
        /// An empty path indicates an error at the result root.
        path: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("conflict initialized response id: expected {0}, got {1}")]
    ConflictInitResponseId(RequestId, RequestId),

    #[error(
        "uncorrelated error response: expected id {expected}, error response carried {received}"
    )]
    UncorrelatedErrorResponse {
        expected: RequestId,
        received: RequestId,
    },

    #[error("connection closed: {0}")]
    ConnectionClosed(String),

    #[error("Send message error {error}, when {context}")]
    TransportError {
        error: DynamicTransportError,
        context: Cow<'static, str>,
    },

    #[error("JSON-RPC error: {0}")]
    JsonRpcError(ErrorData),

    #[error(
        "no compatible protocol version (client: {client_supported:?}, server: {server_supported:?})"
    )]
    NoCompatibleProtocolVersion {
        client_supported: Vec<ProtocolVersion>,
        server_supported: Vec<ProtocolVersion>,
    },

    #[error("discover startup requires at least one preferred protocol version")]
    NoPreferredProtocolVersion,

    #[error("Cancelled")]
    Cancelled,

    #[error("discover and legacy initialize both failed")]
    LegacyFallbackFailed {
        discover: Box<ClientInitializeError>,
        fallback: Box<ClientInitializeError>,
    },

    #[error(
        "Incoming response exceeded the maximum line length ({max_line_length} bytes); \
         raise it with AsyncRwTransport::with_max_line_length \
         (or TokioChildProcessBuilder::max_line_length for a child process)"
    )]
    ResponseTooLarge { max_line_length: usize },
}

impl ClientInitializeError {
    fn unexpected_result<T: DeserializeOwned>(method: &'static str, result: ServerResult) -> Self {
        match typed_result_decode_error::<T>(&result) {
            Some((path, source)) => Self::ResponseDecode {
                method,
                path,
                source,
            },
            None => Self::ExpectedInitResult(Some(result)),
        }
    }

    pub fn transport<T: Transport<RoleClient> + 'static>(
        error: T::Error,
        context: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self::TransportError {
            error: DynamicTransportError::new::<T, _>(error),
            context: context.into(),
        }
    }

    /// The `WWW-Authenticate` challenge from the 401/403 the transport hit
    /// during initialization, if that is why initialization failed.
    ///
    /// This is the trigger of the reactive OAuth flow: feed the challenge to
    /// `AuthorizationRequest::with_challenge` to authorize, then reconnect.
    #[cfg(feature = "transport-streamable-http-client")]
    pub fn auth_challenge(&self) -> Option<&str> {
        use crate::transport::streamable_http_client::{AuthRequiredError, InsufficientScopeError};

        let error = match self {
            Self::TransportError { error, .. } => error,
            // A 401/403 in the fallback phase is still actionable.
            Self::LegacyFallbackFailed { fallback, .. } => {
                return fallback.auth_challenge();
            }
            _ => return None,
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

    /// Returns whether client initialization failed because authorization is required.
    ///
    /// This covers both missing or expired local OAuth authorization and an HTTP
    /// authorization challenge from the MCP server.
    pub fn is_authorization_required(&self) -> bool {
        match self {
            Self::TransportError { error, .. } => error.is_authorization_required(),
            Self::LegacyFallbackFailed { fallback, .. } => fallback.is_authorization_required(),
            _ => false,
        }
    }
}

/// Helper function to get the next message from the stream
async fn expect_next_message<T>(
    transport: &mut T,
    context: &str,
) -> Result<ServerJsonRpcMessage, ClientInitializeError>
where
    T: Transport<RoleClient>,
{
    transport
        .receive()
        .await
        .ok_or_else(|| ClientInitializeError::ConnectionClosed(context.to_string()))
}

/// Whether `expect_response` answers a server ping that arrives before the
/// handshake completes.
#[derive(Clone, Copy)]
enum PreInitPing {
    Answer,
    Ignore,
}

/// Helper function to expect a response from the stream, correlated to
/// `expected_id`.
///
/// Both success and error responses are checked here: a mismatched id on a
/// success response is `ConflictInitResponseId`; on an error response (whose
/// `id` is optional per spec) it is `UncorrelatedErrorResponse`. The caller
/// never sees an uncorrelated response. During timeout fallback, replies to
/// the abandoned discovery request are skipped while waiting for `initialize`.
///
/// A server ping is answered only with `PreInitPing::Answer`. The discover
/// wait, including Auto's timeout-bounded probe, leaves it unanswered:
/// 2026-07-28 has no ping, and a cancelled send could leave a partial frame.
async fn expect_response<T, S>(
    transport: &mut T,
    context: &str,
    service: &S,
    peer: Peer<RoleClient>,
    expected_id: &RequestId,
    pre_init_ping: PreInitPing,
    timed_out_probe: Option<&RequestId>,
) -> Result<ServerResult, ClientInitializeError>
where
    T: Transport<RoleClient> + 'static,
    S: Service<RoleClient>,
{
    let is_timed_out_probe =
        |id: &RequestId| timed_out_probe.is_some_and(|probe| probe.matches_response_id(id));
    loop {
        let message = expect_next_message(transport, context).await?;
        match message {
            ServerJsonRpcMessage::Response(JsonRpcResponse { id, result, .. }) => {
                if is_timed_out_probe(&id) {
                    continue;
                }
                if !expected_id.matches_response_id(&id) {
                    return Err(ClientInitializeError::ConflictInitResponseId(
                        expected_id.clone(),
                        id,
                    ));
                }
                return Ok(result);
            }
            ServerJsonRpcMessage::Error(error) => {
                if error.id.as_ref().is_some_and(is_timed_out_probe) {
                    continue;
                }
                return Err(match &error.id {
                    Some(id) if expected_id.matches_response_id(id) => {
                        if let Some(max_line_length) = error.error.oversized_message_limit() {
                            ClientInitializeError::ResponseTooLarge { max_line_length }
                        } else {
                            ClientInitializeError::JsonRpcError(error.error)
                        }
                    }
                    // Spec: error id is optional; a server that cannot read
                    // the request id omits it. The error is still a response
                    // to our request, so it remains available to the caller.
                    None => {
                        if let Some(max_line_length) = error.error.oversized_message_limit() {
                            ClientInitializeError::ResponseTooLarge { max_line_length }
                        } else {
                            ClientInitializeError::JsonRpcError(error.error)
                        }
                    }
                    Some(id) => ClientInitializeError::UncorrelatedErrorResponse {
                        expected: expected_id.clone(),
                        received: id.clone(),
                    },
                });
            }
            // Server could send logging messages before handshake
            ServerJsonRpcMessage::Notification(mut notification) => {
                let ServerNotification::LoggingMessageNotification(logging) =
                    &mut notification.notification
                else {
                    tracing::warn!(
                        method = notification.notification.method(),
                        "Received unexpected message"
                    );
                    tracing::trace!(?notification, "unexpected message payload");
                    continue;
                };

                let mut context = NotificationContext {
                    peer: peer.clone(),
                    meta: NotificationMetaObject::default(),
                    extensions: Extensions::default(),
                };

                if let Some(meta) = logging.extensions.get_mut::<NotificationMetaObject>() {
                    std::mem::swap(&mut context.meta, meta);
                }
                std::mem::swap(&mut context.extensions, &mut logging.extensions);

                if let Err(error) = service
                    .handle_notification(notification.notification, context)
                    .await
                {
                    tracing::warn!(?error, "Handle logging before handshake failed.");
                }
            }
            // Server could send pings before handshake
            ServerJsonRpcMessage::Request(request)
                if matches!(request.request, ServerRequest::PingRequest(_)) =>
            {
                match pre_init_ping {
                    PreInitPing::Answer => {
                        transport
                            .send(ClientJsonRpcMessage::response(
                                ClientResult::empty(()),
                                request.id,
                            ))
                            .await
                            .map_err(|error| {
                                ClientInitializeError::transport::<T>(
                                    error,
                                    "send pre-init ping response",
                                )
                            })?;
                    }
                    PreInitPing::Ignore => tracing::trace!("Received ping request. Ignored."),
                }
            }
            // Server SHOULD NOT send any other messages before handshake. We ignore them anyway
            _ => {
                tracing::warn!("Received unexpected message");
                tracing::trace!(?message, "unexpected message payload");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(clippy::exhaustive_structs, reason = "intentionally exhaustive")]
pub struct RoleClient;

/// Select the first client-preferred protocol version supported by the server.
///
/// Returns `None` when no version is shared.
pub fn select_protocol_version(
    client_preference: &[ProtocolVersion],
    server_supported: &[ProtocolVersion],
) -> Option<ProtocolVersion> {
    client_preference
        .iter()
        .find(|version| server_supported.contains(version))
        .cloned()
}

impl ServiceRole for RoleClient {
    type Req = ClientRequest;
    type Resp = ClientResult;
    type Not = ClientNotification;
    type PeerReq = ServerRequest;
    type PeerResp = ServerResult;
    type PeerNot = ServerNotification;
    type Info = ClientConfig;
    type PeerInfo = ServerPeerInfo;
    type InitializeError = ClientInitializeError;
    const IS_CLIENT: bool = true;

    fn peer_request_method(peer_request: &Self::PeerReq) -> Option<&str> {
        Some(peer_request.method())
    }

    fn peer_notification_method(peer_notification: &Self::PeerNot) -> Option<&str> {
        Some(peer_notification.method())
    }

    fn configure_direct_peer(peer: &Peer<Self>, info: &Self::Info) {
        let Some(server_info) = peer.peer_info() else {
            return;
        };
        if server_info.protocol_version.has_initialize() {
            return;
        }
        peer.set_client_request_metadata(ClientRequestMetadata {
            protocol_version: server_info.protocol_version.clone(),
            client_info: info.client_info.clone(),
            client_capabilities: info.capabilities.clone(),
        });
    }

    fn peer_cancelled_params(notification: &Self::PeerNot) -> Option<&CancelledNotificationParam> {
        match notification {
            ServerNotification::CancelledNotification(notification) => Some(&notification.params),
            _ => None,
        }
    }

    fn outbound_progress_token(notification: &Self::Not) -> Option<crate::model::ProgressToken> {
        match notification {
            ClientNotification::ProgressNotification(notification) => {
                Some(notification.params.progress_token.clone())
            }
            ClientNotification::CustomNotification(notification) => {
                super::custom_progress_token(notification)
            }
            _ => None,
        }
    }

    fn peer_cancels_subscriptions(peer: &Peer<Self>) -> bool {
        // Discovery keeps modern lifecycle semantics even with an older application version.
        !super::uses_legacy_lifecycle(
            peer.peer_info()
                .as_deref()
                .map(|info| &info.protocol_version),
            peer.client_request_metadata.get().is_some(),
        )
    }

    fn is_subscription_request(request: &Self::Req) -> bool {
        matches!(request, ClientRequest::SubscriptionsListenRequest(_))
    }

    // 2026-07-28 removed every server-to-client request (SEP-2575, SEP-2322).
    // Match by name: a malformed built-in request deserializes as `CustomRequest`.
    // The error goes out even on Streamable HTTP, which forbids client responses,
    // so the server gets an answer instead of waiting for a timeout.
    fn enforce_peer_request(
        peer_request: &Self::PeerReq,
        peer_info: Option<&Self::PeerInfo>,
    ) -> Result<(), ErrorData> {
        const REMOVED: [&str; 4] = [
            PingRequestMethod::VALUE,
            ListRootsRequestMethod::VALUE,
            CreateMessageRequestMethod::VALUE,
            ElicitationCreateRequestMethod::VALUE,
        ];
        let method = peer_request.method();
        if !REMOVED.contains(&method)
            || peer_info.is_none_or(|info| info.protocol_version < ProtocolVersion::V_2026_07_28)
        {
            return Ok(());
        }
        Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            method.to_owned(),
            None,
        ))
    }

    async fn invalidate_response_cache(peer: &Peer<Self>, notification: &Self::PeerNot) {
        match notification {
            ServerNotification::ResourceUpdatedNotification(notification) => {
                peer.invalidate_resource_read_cache(&notification.params.uri)
                    .await;
            }
            ServerNotification::ResourceListChangedNotification(_) => {
                peer.invalidate_resource_list_cache().await;
            }
            ServerNotification::ToolListChangedNotification(_) => {
                peer.invalidate_tool_cache().await;
            }
            ServerNotification::PromptListChangedNotification(_) => {
                peer.invalidate_prompt_cache().await;
            }
            _ => {}
        }
    }
}

pub type ServerSink = Peer<RoleClient>;

/// Default number of notifications buffered for one subscription.
pub const DEFAULT_SUBSCRIPTION_CHANNEL_CAPACITY: usize = 64;

/// How a client-side subscription stream ended.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SubscriptionEnd {
    /// The server returned a final `SubscriptionsListenResult`.
    Graceful(SubscriptionsListenResult),
    /// The transport closed without a final result. Call `Peer::listen` again
    /// after reconnecting; subscription streams are not resumable.
    Abrupt,
    /// The subscription was explicitly cancelled by either peer.
    Cancelled,
    /// The consumer did not drain notifications before the channel filled.
    Lagged { capacity: usize },
}

/// Handle for one active `subscriptions/listen` request.
#[derive(Debug)]
pub struct Subscription {
    id: RequestId,
    acknowledged: SubscriptionFilter,
    notifications: tokio::sync::mpsc::Receiver<ServerNotification>,
    request: Option<RequestHandle<RoleClient>>,
    end: Option<SubscriptionEnd>,
}

type SubscriptionResponse =
    Result<Result<ServerResult, ServiceError>, tokio::sync::oneshot::error::RecvError>;

struct PendingSubscriptionRequest {
    handle: Option<RequestHandle<RoleClient>>,
}

impl PendingSubscriptionRequest {
    fn new(handle: RequestHandle<RoleClient>) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    async fn recv(&mut self) -> Option<SubscriptionResponse> {
        let handle = self.handle.as_mut()?;
        Some((&mut handle.rx).await)
    }

    fn take(&mut self) -> Option<RequestHandle<RoleClient>> {
        self.handle.take()
    }

    fn unregister(&self, id: &RequestId) {
        if let Some(handle) = self.handle.as_ref() {
            handle.peer.unregister_subscription(id);
        }
    }

    /// Retire lagged markers when establishment ends without returning a
    /// `Subscription`: no live handle remains to retry the best-effort
    /// cancellation queued on overflow, which may have been dropped or may
    /// still fail.
    fn retire_lagged(&self) {
        if let Some(handle) = self.handle.as_ref()
            && handle.peer.state.lagged_state(&handle.id).is_some()
        {
            retire_lagged_subscription(&handle.peer, &handle.id);
        }
    }

    fn disarm(&mut self) {
        self.handle.take();
    }

    async fn cancel(&mut self, reason: &'static str) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.cancel(Some(reason.to_owned())).await;
        }
    }
}

impl Drop for PendingSubscriptionRequest {
    fn drop(&mut self) {
        let Some(mut handle) = self.handle.take() else {
            return;
        };
        // Close the receiver before queueing any cancellation, so a
        // fast-failing write reclaims the markers instead of restoring
        // them for an establishment owner that no longer exists.
        handle.rx.close();
        handle.peer.unregister_subscription(&handle.id);
        if handle.peer.state.lagged_state(&handle.id).is_some() {
            // Overflow already removed the responder and no `Subscription`
            // will be returned to retry its cancellation, so retire the
            // lagged markers instead of only trying a best-effort cancel.
            retire_lagged_subscription(&handle.peer, &handle.id);
        } else {
            handle.peer.try_cancel_request(
                handle.id,
                Some("subscription establishment cancelled".to_owned()),
            );
        }
    }
}

/// Tells the server about a request whose caller stopped waiting for it.
///
/// Armed while the response is awaited. Dropping it armed, which happens when
/// the caller drops the future (a `tokio::time::timeout`, a lost `select!`
/// branch), sends a best-effort `notifications/cancelled` for the request, so
/// the server does not keep working on a result nobody will read.
struct AbandonedRequestGuard<'a> {
    peer: &'a Peer<RoleClient>,
    id: Option<RequestId>,
}

impl<'a> AbandonedRequestGuard<'a> {
    const REASON: &'static str = "request abandoned by the caller";

    fn new(peer: &'a Peer<RoleClient>, id: RequestId) -> Self {
        Self { peer, id: Some(id) }
    }

    fn disarm(&mut self) {
        self.id.take();
    }
}

impl Drop for AbandonedRequestGuard<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        self.peer
            .try_cancel_request(id, Some(Self::REASON.to_owned()));
    }
}

/// Retire a lagged subscription whose consumer finished or dropped it: no
/// live handle remains to retry the best-effort cancellation queued on
/// overflow, which may have been dropped or may still fail. Drive one
/// awaited cancellation (coalesced onto any pending write) so the lagged
/// markers are delivered or reclaimed instead of retained until shutdown.
/// The cancellation is queued through the runtime-independent outbound
/// channel first; only a full queue falls back to a spawned awaited
/// cancellation on the consumer's runtime.
fn retire_lagged_subscription(peer: &Peer<RoleClient>, id: &RequestId) {
    {
        // Finish and retire the in-flight marker under the responses
        // lock, serializing with failed-cancel restoration: a handler
        // that already read `Some(false)` reinserts the ID under the
        // same lock, so it either runs entirely before this section
        // (the restored ID is removed here) or entirely after (it
        // sees the finished marker and reclaims instead of restoring).
        // Without the lock, the queue-full no-runtime path below could
        // remove both markers inside restoration and leave its cached
        // restore as an orphan in-flight ID.
        let _responses = peer.state.lock();
        if !peer.state.finish_lagged(id) {
            return;
        }
        peer.state.remove_in_flight_exact(id);
    }
    // Queue a best-effort cancellation first through the
    // runtime-independent outbound channel while the finished lagged
    // marker authorizes it: the consumer may be dropping on a plain
    // thread or under an entered-but-idle runtime whose spawned tasks
    // are never polled, while the service still runs elsewhere. The
    // write outcome removes the markers (a failure reclaims them
    // because the marker is finished).
    if peer.try_cancel_request(
        id.clone(),
        Some("subscription notification buffer full".to_owned()),
    ) {
        return;
    }
    // The outbound queue is full: drive one awaited cancellation so it
    // is queued once space frees, coalesced onto any pending write.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        peer.state.remove_lagged_markers(id);
        return;
    };
    let peer = peer.clone();
    let id = id.clone();
    // Construct the armed reclaim guard before spawning and move it into
    // the future: if the task is dropped before completing — including
    // an unpolled task discarded on runtime shutdown — reclaim the
    // markers instead of retaining them until service shutdown.
    struct ReclaimOnDrop {
        peer: Peer<RoleClient>,
        id: RequestId,
        armed: bool,
    }
    impl Drop for ReclaimOnDrop {
        fn drop(&mut self) {
            if self.armed {
                self.peer.state.remove_lagged_markers(&self.id);
            }
        }
    }
    let guard = ReclaimOnDrop {
        peer: peer.clone(),
        id: id.clone(),
        armed: true,
    };
    runtime.spawn(async move {
        let mut guard = guard;
        let notification = CancelledNotification::new(CancelledNotificationParam::new(
            Some(id.clone()),
            Some("subscription notification buffer full".to_owned()),
        ));
        if peer
            .send_notification_inner(notification.into(), true)
            .await
            .is_err()
        {
            peer.state.remove_lagged_markers(&id);
        }
        guard.armed = false;
    });
}

impl Subscription {
    /// Return the originating listen request ID.
    pub fn id(&self) -> &RequestId {
        &self.id
    }

    /// Return the notification filter accepted by the server.
    pub fn acknowledged(&self) -> &SubscriptionFilter {
        &self.acknowledged
    }

    /// Return the terminal state after this subscription has ended.
    pub fn end(&self) -> Option<&SubscriptionEnd> {
        self.end.as_ref()
    }

    /// Receive the next notification, or `None` after the subscription ends.
    ///
    /// A graceful final result and an abrupt transport close are distinguished
    /// through [`Self::end`].
    ///
    /// # Errors
    ///
    /// Returns a service or protocol error when the stream carries an invalid
    /// message, an unexpected final result, or another request failure.
    pub async fn next(&mut self) -> Result<Option<ServerNotification>, ServiceError> {
        if self.end.is_some() {
            return Ok(None);
        }
        let Some(request) = self.request.as_mut() else {
            self.end = Some(SubscriptionEnd::Abrupt);
            return Ok(None);
        };

        tokio::select! {
            biased;
            notification = self.notifications.recv() => {
                let Some(notification) = notification else {
                    let response = (&mut request.rx).await;
                    return self.handle_response(response);
                };
                if let ServerNotification::CancelledNotification(cancelled) = &notification {
                    if cancelled.params.request_id.as_ref() != Some(&self.id) {
                        self.cancel_as_abrupt("subscription cancellation ID mismatch")
                            .await;
                        return Err(ServiceError::UnexpectedResponse);
                    }
                    self.finish(SubscriptionEnd::Cancelled);
                    return Ok(None);
                }
                if notification.get_meta().subscription_id().as_ref() != Some(&self.id) {
                    self.cancel_as_abrupt("subscription notification ID mismatch")
                        .await;
                    return Err(ServiceError::UnexpectedResponse);
                }
                if !self.accepts(&notification) {
                    self.cancel_as_abrupt(
                        "subscription notification was outside the acknowledged filter",
                    )
                    .await;
                    return Err(ServiceError::UnexpectedResponse);
                }
                Ok(Some(notification))
            }
            response = &mut request.rx => {
                self.handle_response(response)
            }
        }
    }

    /// Cancel this subscription.
    ///
    /// # Errors
    ///
    /// Returns a transport error when the cancellation signal cannot be sent.
    pub async fn cancel(&mut self) -> Result<(), ServiceError> {
        self.cancel_with_reason(None).await
    }

    /// Cancel this subscription with a diagnostic reason.
    ///
    /// # Errors
    ///
    /// Returns a transport error when the cancellation signal cannot be sent.
    pub async fn cancel_with_reason(&mut self, reason: Option<String>) -> Result<(), ServiceError> {
        let Some(request) = self.request.take() else {
            return Ok(());
        };
        request.cancel(reason).await?;
        self.end = Some(SubscriptionEnd::Cancelled);
        Ok(())
    }

    fn finish(&mut self, end: SubscriptionEnd) {
        if let Some(request) = self.request.take() {
            request.peer.unregister_subscription(&self.id);
            if matches!(end, SubscriptionEnd::Lagged { .. }) {
                retire_lagged_subscription(&request.peer, &self.id);
            }
        }
        self.end = Some(end);
    }

    async fn cancel_as_abrupt(&mut self, reason: &'static str) {
        if let Some(request) = self.request.take() {
            let _ = request.cancel(Some(reason.to_owned())).await;
        }
        self.end = Some(SubscriptionEnd::Abrupt);
    }

    fn accepts(&self, notification: &ServerNotification) -> bool {
        match notification {
            ServerNotification::ToolListChangedNotification(_) => {
                self.acknowledged.tools_list_changed == Some(true)
            }
            ServerNotification::PromptListChangedNotification(_) => {
                self.acknowledged.prompts_list_changed == Some(true)
            }
            ServerNotification::ResourceListChangedNotification(_) => {
                self.acknowledged.resources_list_changed == Some(true)
            }
            ServerNotification::ResourceUpdatedNotification(update) => self
                .acknowledged
                .resource_subscriptions
                .as_ref()
                .is_some_and(|uris| uris.contains(&update.params.uri)),
            ServerNotification::SubscriptionsAcknowledgedNotification(_)
            | ServerNotification::CancelledNotification(_)
            | ServerNotification::ProgressNotification(_)
            | ServerNotification::LoggingMessageNotification(_)
            | ServerNotification::TaskStatusNotification(_)
            | ServerNotification::CustomNotification(_) => false,
        }
    }

    fn handle_response(
        &mut self,
        response: SubscriptionResponse,
    ) -> Result<Option<ServerNotification>, ServiceError> {
        let response = match response {
            Ok(response) => response,
            Err(_) => {
                self.finish(SubscriptionEnd::Abrupt);
                return Ok(None);
            }
        };
        let response = match response {
            Ok(response) => response,
            Err(ServiceError::TransportClosed) => {
                self.finish(SubscriptionEnd::Abrupt);
                return Ok(None);
            }
            Err(ServiceError::SubscriptionLagged { capacity }) => {
                self.finish(SubscriptionEnd::Lagged { capacity });
                return Ok(None);
            }
            Err(error) => {
                self.finish(SubscriptionEnd::Abrupt);
                return Err(error);
            }
        };
        let ServerResult::SubscriptionsListenResult(result) = response else {
            self.finish(SubscriptionEnd::Abrupt);
            return Err(ServiceError::UnexpectedResponse);
        };
        if !result.result_type.is_complete()
            || result.meta.subscription_id().as_ref() != Some(&self.id)
        {
            self.finish(SubscriptionEnd::Abrupt);
            return Err(ServiceError::UnexpectedResponse);
        }
        self.finish(SubscriptionEnd::Graceful(result));
        Ok(None)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let Some(mut request) = self.request.take() else {
            return;
        };
        // Close first so an overflow racing this drop records the lagged
        // subscription as already finished instead of awaiting a retry
        // from a handle that no longer exists. Closing the response
        // receiver before queueing the cancellation likewise keeps a
        // fast-failing write from restoring tracking for a dead owner.
        self.notifications.close();
        request.rx.close();
        request.peer.unregister_subscription(&self.id);
        if request.peer.state.lagged_state(&self.id).is_some() {
            retire_lagged_subscription(&request.peer, &self.id);
        } else {
            request.peer.try_cancel_request(
                self.id.clone(),
                Some("subscription handle dropped".to_owned()),
            );
        }
    }
}

/// Selects how a client establishes its MCP lifecycle.
///
/// Existing [`ServiceExt::serve`] behavior remains legacy initialization.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientLifecycleMode {
    /// Use the legacy `initialize` / `notifications/initialized` handshake.
    Initialize,
    /// Use `server/discover` and send self-contained per-request metadata.
    Discover {
        preferred_versions: Vec<ProtocolVersion>,
    },
    /// Probe with `server/discover`, falling back when the peer reports that it is legacy or does
    /// not respond within 10 seconds.
    Auto {
        preferred_versions: Vec<ProtocolVersion>,
        legacy_version: Option<ProtocolVersion>,
    },
}

const DEFAULT_AUTO_DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);

/// Client-specific lifecycle entry points.
pub trait ClientServiceExt: Service<RoleClient> + Sized {
    fn serve_with_lifecycle<T, E, A>(
        self,
        transport: T,
        lifecycle: ClientLifecycleMode,
    ) -> impl Future<Output = Result<RunningService<RoleClient, Self>, ClientInitializeError>>
    + MaybeSendFuture
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        serve_client_with_lifecycle(self, transport, lifecycle)
    }
}

impl<S: Service<RoleClient>> ClientServiceExt for S {}

impl<S: Service<RoleClient>> ServiceExt<RoleClient> for S {
    fn serve_with_ct<T, E, A>(
        self,
        transport: T,
        ct: CancellationToken,
    ) -> impl Future<Output = Result<RunningService<RoleClient, Self>, ClientInitializeError>>
    + MaybeSendFuture
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
        Self: Sized,
    {
        serve_client_with_ct(self, transport, ct)
    }
}

pub async fn serve_client<S, T, E, A>(
    service: S,
    transport: T,
) -> Result<RunningService<RoleClient, S>, ClientInitializeError>
where
    S: Service<RoleClient>,
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    serve_client_with_lifecycle_and_ct(
        service,
        transport,
        ClientLifecycleMode::Initialize,
        Default::default(),
    )
    .await
}

pub async fn serve_client_with_ct<S, T, E, A>(
    service: S,
    transport: T,
    ct: CancellationToken,
) -> Result<RunningService<RoleClient, S>, ClientInitializeError>
where
    S: Service<RoleClient>,
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    serve_client_with_lifecycle_and_ct(service, transport, ClientLifecycleMode::Initialize, ct)
        .await
}

pub async fn serve_client_with_lifecycle<S, T, E, A>(
    service: S,
    transport: T,
    lifecycle: ClientLifecycleMode,
) -> Result<RunningService<RoleClient, S>, ClientInitializeError>
where
    S: Service<RoleClient>,
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    serve_client_with_lifecycle_and_ct(service, transport, lifecycle, Default::default()).await
}

pub async fn serve_client_with_lifecycle_and_ct<S, T, E, A>(
    service: S,
    transport: T,
    lifecycle: ClientLifecycleMode,
    ct: CancellationToken,
) -> Result<RunningService<RoleClient, S>, ClientInitializeError>
where
    S: Service<RoleClient>,
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    tokio::select! {
        result = serve_client_with_ct_inner(
            service,
            transport.into_transport(),
            lifecycle,
            ct.clone(),
            DEFAULT_AUTO_DISCOVER_TIMEOUT,
        ) => { result }
        _ = ct.cancelled() => {
            Err(ClientInitializeError::Cancelled)
        }
    }
}

async fn serve_client_with_ct_inner<S, T>(
    service: S,
    transport: T,
    lifecycle: ClientLifecycleMode,
    ct: CancellationToken,
    auto_discover_timeout: Duration,
) -> Result<RunningService<RoleClient, S>, ClientInitializeError>
where
    S: Service<RoleClient>,
    T: Transport<RoleClient> + 'static,
{
    let mut transport = transport.into_transport();
    let (peer, peer_rx) = Peer::new(Arc::<AtomicU32RequestIdProvider>::default(), None);
    let mut last_discover_id = None;
    let client_info = service.get_info();

    match lifecycle {
        ClientLifecycleMode::Initialize => {
            legacy_startup(&service, &mut transport, &peer, client_info, None).await?;
        }
        ClientLifecycleMode::Discover { preferred_versions } => {
            match discover_startup(
                &service,
                &mut transport,
                &mut last_discover_id,
                &peer,
                &client_info,
                preferred_versions,
            )
            .await?
            {
                DiscoverOutcome::Modern => {}
                // Discover mode does not fall back; a legacy server is an error.
                DiscoverOutcome::Legacy(error) => return Err(*error),
            }
        }
        ClientLifecycleMode::Auto {
            preferred_versions,
            legacy_version,
        } => {
            let discover_result = tokio::time::timeout(
                auto_discover_timeout,
                discover_startup(
                    &service,
                    &mut transport,
                    &mut last_discover_id,
                    &peer,
                    &client_info,
                    preferred_versions,
                ),
            )
            .await;
            match discover_result {
                Ok(Ok(DiscoverOutcome::Modern)) => {}
                Ok(Ok(DiscoverOutcome::Legacy(discover_error))) => {
                    let mut legacy_info = client_info;
                    if let Some(version) = legacy_version {
                        legacy_info.protocol_version = version;
                    }
                    if let Err(fallback_error) =
                        legacy_startup(&service, &mut transport, &peer, legacy_info, None).await
                    {
                        return Err(ClientInitializeError::LegacyFallbackFailed {
                            discover: discover_error,
                            fallback: Box::new(fallback_error),
                        });
                    }
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    let mut legacy_info = client_info;
                    if let Some(version) = legacy_version {
                        legacy_info.protocol_version = version;
                    }
                    legacy_startup(
                        &service,
                        &mut transport,
                        &peer,
                        legacy_info,
                        last_discover_id.as_ref(),
                    )
                    .await?;
                }
            }
        }
    }
    Ok(serve_inner(
        service,
        transport,
        peer,
        peer_rx,
        VecDeque::new(),
        false,
        ct,
    ))
}

/// Modern-era JSON-RPC error codes a server can return from `server/discover`
/// without being legacy. Version negotiation (`UNSUPPORTED_PROTOCOL_VERSION`)
/// is handled by `discover_startup`'s own retry loop and never reaches the
/// classification below.
///
/// `ErrorCode` is an open integer type, so this cannot be exhaustive: if a
/// future revision adds another modern-era rejection code, add it here.
fn is_modern_rejection_code(code: crate::model::ErrorCode) -> bool {
    matches!(
        code,
        crate::model::ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY
            | crate::model::ErrorCode::HEADER_MISMATCH
    )
}

/// The outcome of a `server/discover` probe, classified at the point where all
/// the context (request id, response correlation, transport state) is still
/// available.
///
/// `Legacy` is returned only when the probe produced a complete, correlated
/// JSON-RPC error whose code is not a modern-era rejection — i.e. the
/// transport is in a known-good state and the error identifies the peer as
/// legacy per the 2026-07-28 backward-compatibility guidance. Every other
/// failure (transport error, uncorrelated response, modern rejection, etc.)
/// becomes `Err` so the caller surfaces it instead of retrying.
enum DiscoverOutcome {
    /// The server speaks the modern protocol; discovery succeeded.
    Modern,
    /// The server is legacy: discovery received a correlated, non-modern
    /// JSON-RPC error. The transport is still usable for a legacy `initialize`
    /// handshake. The original error is preserved so a failed fallback can
    /// report both phases.
    Legacy(Box<ClientInitializeError>),
}

async fn legacy_startup<S, T>(
    service: &S,
    transport: &mut T,
    peer: &Peer<RoleClient>,
    client_info: InitializeRequestParams,
    timed_out_probe: Option<&RequestId>,
) -> Result<(), ClientInitializeError>
where
    S: Service<RoleClient>,
    T: Transport<RoleClient> + 'static,
{
    let id = peer.request_id_provider.next_request_id();
    let client_info_for_meta = client_info.clone();
    let init_request = InitializeRequest {
        method: Default::default(),
        params: client_info,
        extensions: Default::default(),
    };
    transport
        .send(ClientJsonRpcMessage::request(
            ClientRequest::InitializeRequest(init_request),
            id.clone(),
        ))
        .await
        .map_err(|error| ClientInitializeError::TransportError {
            error: DynamicTransportError::new::<T, _>(error),
            context: "send initialize request".into(),
        })?;

    let response = expect_response(
        transport,
        "initialize response",
        service,
        peer.clone(),
        &id,
        PreInitPing::Answer,
        timed_out_probe,
    )
    .await?;

    let ServerResult::InitializeResult(initialize_result) = response else {
        return Err(
            ClientInitializeError::unexpected_result::<InitializeResult>(
                InitializeResultMethod::VALUE,
                response,
            ),
        );
    };
    let requested_version = &client_info_for_meta.protocol_version;
    let supported_versions = service.supported_protocol_versions();
    let server_version = &initialize_result.protocol_version;
    if server_version != requested_version && !supported_versions.contains(server_version) {
        let mut client_supported = supported_versions.into_owned();
        if !client_supported.contains(requested_version) {
            client_supported.push(requested_version.clone());
        }
        return Err(ClientInitializeError::NoCompatibleProtocolVersion {
            client_supported,
            server_supported: vec![initialize_result.protocol_version],
        });
    }
    // A server may answer `initialize` with a version that has no handshake
    // (e.g. a client pinned past `NO_INITIALIZE` talking to a server that
    // honors it). From there the lifecycle lives in per-request `_meta`, so the
    // metadata has to be seeded now or every later request omits it.
    if !initialize_result.protocol_version.has_initialize() {
        peer.set_client_request_metadata(ClientRequestMetadata {
            protocol_version: initialize_result.protocol_version.clone(),
            client_info: client_info_for_meta.client_info,
            client_capabilities: client_info_for_meta.capabilities,
        });
    }
    peer.set_peer_info(initialize_result.into());

    // send notification
    let notification = ClientJsonRpcMessage::notification(
        ClientNotification::InitializedNotification(InitializedNotification {
            method: Default::default(),
            extensions: Default::default(),
        }),
    );
    transport.send(notification).await.map_err(|error| {
        ClientInitializeError::transport::<T>(error, "send initialized notification")
    })?;
    Ok(())
}

async fn discover_startup<S, T>(
    service: &S,
    transport: &mut T,
    last_discover_id: &mut Option<RequestId>,
    peer: &Peer<RoleClient>,
    client_info: &InitializeRequestParams,
    preferred_versions: Vec<ProtocolVersion>,
) -> Result<DiscoverOutcome, ClientInitializeError>
where
    S: Service<RoleClient>,
    T: Transport<RoleClient> + 'static,
{
    if preferred_versions.is_empty() {
        return Err(ClientInitializeError::NoPreferredProtocolVersion);
    }

    let id_provider = &peer.request_id_provider;
    let mut attempted = Vec::new();
    let mut candidate = preferred_versions[0].clone();
    loop {
        attempted.push(candidate.clone());

        let meta = RequestMetaObject::with_client_context(
            candidate.clone(),
            client_info.client_info.clone(),
            client_info.capabilities.clone(),
        );
        let mut discover = DiscoverRequest::new(DiscoverRequestParams {});
        discover.extensions.insert(meta);
        let id = id_provider.next_request_id();
        *last_discover_id = Some(id.clone());
        transport
            .send(ClientJsonRpcMessage::request(
                ClientRequest::DiscoverRequest(discover),
                id.clone(),
            ))
            .await
            .map_err(|error| {
                ClientInitializeError::transport::<T>(error, "send discover request")
            })?;

        match expect_response(
            transport,
            "discover response",
            service,
            peer.clone(),
            &id,
            PreInitPing::Ignore,
            None,
        )
        .await
        {
            Ok(ServerResult::DiscoverResult(result)) => {
                let Some(selected) =
                    select_protocol_version(&preferred_versions, &result.supported_versions)
                else {
                    return Err(ClientInitializeError::NoCompatibleProtocolVersion {
                        client_supported: preferred_versions,
                        server_supported: result.supported_versions,
                    });
                };
                peer.set_peer_info(ServerPeerInfo::from_discover_result(
                    selected.clone(),
                    result,
                ));
                peer.set_client_request_metadata(ClientRequestMetadata {
                    protocol_version: selected,
                    client_info: client_info.client_info.clone(),
                    client_capabilities: client_info.capabilities.clone(),
                });
                return Ok(DiscoverOutcome::Modern);
            }
            Ok(response) => {
                return Err(ClientInitializeError::unexpected_result::<DiscoverResult>(
                    DiscoverRequestMethod::VALUE,
                    response,
                ));
            }
            Err(ClientInitializeError::JsonRpcError(error))
                if error.code == crate::model::ErrorCode::UNSUPPORTED_PROTOCOL_VERSION =>
            {
                let supported = error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("supported"))
                    .cloned()
                    .and_then(|value| serde_json::from_value::<Vec<ProtocolVersion>>(value).ok())
                    .unwrap_or_default();
                let may_retry_current = attempted
                    .iter()
                    .filter(|version| *version == &candidate)
                    .count()
                    == 1;
                let next = preferred_versions
                    .iter()
                    .find(|version| {
                        supported.contains(version)
                            && (!attempted.contains(version)
                                || (may_retry_current && *version == &candidate))
                    })
                    .cloned();
                let Some(next) = next else {
                    return Err(ClientInitializeError::NoCompatibleProtocolVersion {
                        client_supported: preferred_versions,
                        server_supported: supported,
                    });
                };
                candidate = next;
            }
            // A correlated JSON-RPC error that is not a modern-era rejection
            // and not a version-negotiation signal: the server is legacy.
            // The transport delivered a complete response, so a legacy
            // `initialize` can follow on the same connection.
            Err(error)
                if matches!(
                    &error,
                    ClientInitializeError::JsonRpcError(data)
                        if !is_modern_rejection_code(data.code)
                ) =>
            {
                return Ok(DiscoverOutcome::Legacy(Box::new(error)));
            }
            Err(error) => return Err(error),
        }
    }
}

const DISCOVER_CACHE_PREFIX: &str = "server/discover:";
const TOOL_LIST_CACHE_PREFIX: &str = "tools/list:";
const PROMPT_LIST_CACHE_PREFIX: &str = "prompts/list:";
const RESOURCE_LIST_CACHE_PREFIX: &str = "resources/list:";
const RESOURCE_TEMPLATE_LIST_CACHE_PREFIX: &str = "resources/templates/list:";
const RESOURCE_READ_CACHE_PREFIX: &str = "resources/read:";

fn is_auth_transport_error(error: &ServiceError) -> bool {
    if error.is_authorization_required() {
        return true;
    }
    #[cfg(feature = "transport-streamable-http-client")]
    if error.auth_challenge().is_some() {
        return true;
    }
    false
}

/// Returns whether `error` represents an availability failure for which a
/// stale cached response may be served under `serve_stale_on_error`.
///
/// Authoritative server rejections (`McpError`), authorization failures
/// (401/403 / OAuth challenges), protocol mismatches (`UnexpectedResponse`
/// and `ResponseDecode`), and explicit cancellations (`Cancelled`) must
/// propagate instead of being masked by stale data.
fn is_stale_fallback_eligible(error: &ServiceError) -> bool {
    match error {
        ServiceError::TransportClosed | ServiceError::Timeout { .. } => true,
        ServiceError::TransportSend(_) => !is_auth_transport_error(error),
        ServiceError::McpError(_)
        | ServiceError::UnexpectedResponse
        | ServiceError::ResponseDecode { .. }
        | ServiceError::Cancelled { .. }
        | ServiceError::SubscriptionLagged { .. }
        | ServiceError::InputRequiredRoundsExceeded { .. }
        | ServiceError::ListPaginationExceeded { .. }
        | ServiceError::ResponseTooLarge { .. } => false,
    }
}

/// Returns whether `error` is an authoritative rejection that should drop the
/// corresponding cached entry so a later transient transport failure cannot
/// resurrect deleted or unauthorized data.
fn should_invalidate_cache_on_error(error: &ServiceError) -> bool {
    match error {
        ServiceError::McpError(_) => true,
        ServiceError::TransportSend(_) => is_auth_transport_error(error),
        _ => false,
    }
}

// Cache keys are built only from the request method plus the parameters that
// affect the result (SEP-2549). Request `_meta` (progress tokens, trace
// context, etc.) does not affect the result, so it is deliberately excluded to
// avoid fragmenting the cache across otherwise-identical requests.
fn discover_cache_key() -> String {
    // `server/discover` carries no result-affecting parameters.
    DISCOVER_CACHE_PREFIX.to_string()
}

fn list_response_cache_key(prefix: &str, params: &Option<PaginatedRequestParams>) -> String {
    // Only the pagination cursor affects which page is returned.
    let cursor = params.as_ref().and_then(|params| params.cursor.as_deref());
    let cursor =
        serde_json::to_string(&cursor).expect("serializing a pagination cursor cannot fail");
    format!("{prefix}{cursor}")
}

fn resource_read_cache_key(params: &ReadResourceRequestParams) -> Option<String> {
    // MRTR retries depend on inputs that are not part of the cache key and MUST
    // NOT be cached.
    if params.input_responses.is_some() || params.request_state.is_some() {
        return None;
    }
    // Only the URI affects the result.
    Some(resource_read_cache_prefix_for_uri(&params.uri))
}

fn resource_read_cache_prefix_for_uri(uri: &str) -> String {
    let uri = serde_json::to_string(uri).expect("serializing a resource URI cannot fail");
    format!("{RESOURCE_READ_CACHE_PREFIX}{uri}:")
}

fn request_uses_cursor(params: &Option<PaginatedRequestParams>) -> bool {
    params
        .as_ref()
        .and_then(|params| params.cursor.as_ref())
        .is_some()
}

macro_rules! method {
    ($(#[$meta:meta])* peer_req $method:ident $Req:ident() => $Resp: ident ) => {
        $(#[$meta])*
        pub async fn $method(&self) -> Result<$Resp, ServiceError> {
            let result = self
                .send_request_cancel_on_drop(ClientRequest::$Req($Req {
                    method: Default::default(),
                }))
                .await?;
            match result {
                ServerResult::$Resp(result) => Ok(result),
                _ => Err(ServiceError::UnexpectedResponse),
            }
        }
    };
    ($(#[$meta:meta])* peer_req $method:ident $Req:ident($Param: ident) => $Resp: ident ) => {
        $(#[$meta])*
        pub async fn $method(&self, params: $Param) -> Result<$Resp, ServiceError> {
            let result = self
                .send_request_cancel_on_drop(ClientRequest::$Req($Req {
                    method: Default::default(),
                    params,
                    extensions: Default::default(),
                }))
                .await?;
            match result {
                ServerResult::$Resp(result) => Ok(result),
                _ => Err(ServiceError::UnexpectedResponse),
            }
        }
    };
    ($(#[$meta:meta])* peer_req $method:ident $Req:ident($Param: ident)? => $Resp: ident ) => {
        $(#[$meta])*
        pub async fn $method(&self, params: Option<$Param>) -> Result<$Resp, ServiceError> {
            let result = self
                .send_request_cancel_on_drop(ClientRequest::$Req($Req {
                    method: Default::default(),
                    params,
                    extensions: Default::default(),
                }))
                .await?;
            match result {
                ServerResult::$Resp(result) => Ok(result),
                _ => Err(ServiceError::UnexpectedResponse),
            }
        }
    };
    ($(#[$meta:meta])* peer_req $method:ident $Req:ident($Param: ident)) => {
        $(#[$meta])*
        pub async fn $method(&self, params: $Param) -> Result<(), ServiceError> {
            let result = self
                .send_request_cancel_on_drop(ClientRequest::$Req($Req {
                    method: Default::default(),
                    params,
                    extensions: Default::default(),
                }))
                .await?;
            if is_empty_result(result) {
                Ok(())
            } else {
                Err(ServiceError::UnexpectedResponse)
            }
        }
    };

    ($(#[$meta:meta])* peer_not $method:ident $Not:ident($Param: ident)) => {
        $(#[$meta])*
        pub async fn $method(&self, params: $Param) -> Result<(), ServiceError> {
            self.send_notification(ClientNotification::$Not($Not {
                method: Default::default(),
                params,
                extensions: Default::default(),
            }))
            .await?;
            Ok(())
        }
    };
    ($(#[$meta:meta])* peer_not $method:ident $Not:ident) => {
        $(#[$meta])*
        pub async fn $method(&self) -> Result<(), ServiceError> {
            self.send_notification(ClientNotification::$Not($Not {
                method: Default::default(),
                extensions: Default::default(),
            }))
            .await?;
            Ok(())
        }
    };
}

impl Peer<RoleClient> {
    /// Open a long-lived notification subscription and wait for its acknowledgment.
    ///
    /// Notifications routed to the returned [`Subscription`] are not also
    /// delivered through [`ClientHandler`](crate::ClientHandler) callbacks.
    ///
    /// # Errors
    ///
    /// Returns a service, transport, or protocol error when the request cannot
    /// be established or the acknowledgment is invalid.
    pub async fn listen(
        &self,
        notifications: SubscriptionFilter,
    ) -> Result<Subscription, ServiceError> {
        self.listen_with_channel_capacity_inner(
            notifications,
            DEFAULT_SUBSCRIPTION_CHANNEL_CAPACITY,
        )
        .await
    }

    /// Open a subscription with an explicit notification buffer capacity.
    ///
    /// Notifications routed to the returned [`Subscription`] are not also
    /// delivered through [`ClientHandler`](crate::ClientHandler) callbacks.
    ///
    /// # Errors
    ///
    /// Returns a service, transport, or protocol error when the request cannot
    /// be established or the acknowledgment is invalid.
    pub async fn listen_with_capacity(
        &self,
        notifications: SubscriptionFilter,
        channel_capacity: NonZeroUsize,
    ) -> Result<Subscription, ServiceError> {
        self.listen_with_channel_capacity_inner(notifications, channel_capacity.get())
            .await
    }

    async fn listen_with_channel_capacity_inner(
        &self,
        notifications: SubscriptionFilter,
        channel_capacity: usize,
    ) -> Result<Subscription, ServiceError> {
        let request = ClientRequest::SubscriptionsListenRequest(SubscriptionsListenRequest::new(
            SubscriptionsListenRequestParams::new(notifications.clone()),
        ));
        let (handle, subscription_notifications) = self
            .send_subscription_request(request, PeerRequestOptions::no_options(), channel_capacity)
            .await?;
        let id = handle.id.clone();
        let mut pending = PendingSubscriptionRequest::new(handle);
        // Declared after `pending` so abandoning this future closes the
        // notification receiver first: an overflow racing the drop then
        // records the lagged subscription as already finished, and the
        // guard's drop retires its markers.
        let mut subscription_notifications = subscription_notifications;

        tokio::select! {
            biased;
            notification = subscription_notifications.recv() => {
                let Some(notification) = notification else {
                    pending.cancel("subscription stream closed before acknowledgment").await;
                    return Err(ServiceError::TransportClosed);
                };
                if notification.get_meta().subscription_id().as_ref() != Some(&id) {
                    pending.cancel("subscription acknowledgment ID mismatch").await;
                    return Err(ServiceError::UnexpectedResponse);
                }
                let ServerNotification::SubscriptionsAcknowledgedNotification(
                    acknowledgment,
                ) = notification else {
                    pending.cancel("notification received before subscription acknowledgment").await;
                    return Err(ServiceError::UnexpectedResponse);
                };
                let accepted = acknowledgment.params.notifications;
                if !accepted.is_subset_of(&notifications) {
                    pending.cancel("subscription acknowledged an unrequested filter").await;
                    return Err(ServiceError::UnexpectedResponse);
                }
                let Some(handle) = pending.take() else {
                    return Err(ServiceError::TransportClosed);
                };
                Ok(Subscription {
                    id,
                    acknowledged: accepted,
                    notifications: subscription_notifications,
                    request: Some(handle),
                    end: None,
                })
            }
            response = pending.recv() => {
                pending.unregister(&id);
                // A lagged error ends establishment without a
                // `Subscription` to retry the overflow cancellation.
                pending.retire_lagged();
                pending.disarm();
                let Some(response) = response else {
                    return Err(ServiceError::TransportClosed);
                };
                match response {
                    Ok(Err(error)) => Err(error),
                    Ok(Ok(_)) => Err(ServiceError::UnexpectedResponse),
                    Err(_) => Err(ServiceError::TransportClosed),
                }
            }
        }
    }

    /// Discover the server's supported protocol versions and capabilities.
    ///
    /// The high-level client currently exposes this peer only after initialization;
    /// pre-initialization probing is planned as follow-up work.
    pub async fn discover(&self, meta: RequestMetaObject) -> Result<DiscoverResult, ServiceError> {
        let cache_key = discover_cache_key();
        if let Some(ServerResult::DiscoverResult(result)) = self.cached_response(&cache_key).await {
            return Ok(result);
        }
        let generation = self.capture_response_cache_generation().await;
        let mut request = DiscoverRequest::new(DiscoverRequestParams {});
        request.extensions.insert(meta);
        let result = self
            .send_request(ClientRequest::DiscoverRequest(request))
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if let Some(ServerResult::DiscoverResult(result)) = self
                    .stale_cached_response_on_error(&cache_key, &error)
                    .await
                {
                    return Ok(result);
                }
                return Err(error);
            }
        };
        match result {
            ServerResult::DiscoverResult(result) => {
                self.cache_result(
                    Some(cache_key),
                    Some(result.ttl_ms),
                    Some(result.cache_scope),
                    generation,
                    ServerResult::DiscoverResult(result.clone()),
                )
                .await;
                Ok(result)
            }
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    async fn stale_cached_response_on_error(
        &self,
        logical_key: &str,
        error: &ServiceError,
    ) -> Option<ServerResult> {
        if is_stale_fallback_eligible(error) {
            return self.stale_cached_response(logical_key).await;
        }
        if should_invalidate_cache_on_error(error) {
            self.invalidate_cached_response(logical_key).await;
        }
        None
    }

    async fn cache_result(
        &self,
        cache_key: Option<String>,
        ttl_ms: Option<u64>,
        cache_scope: Option<CacheScope>,
        generation: CacheGeneration,
        result: ServerResult,
    ) {
        let Some(cache_key) = cache_key else {
            return;
        };
        self.cache_response_with_generation(cache_key, result, ttl_ms, cache_scope, generation)
            .await;
    }

    pub(crate) async fn invalidate_tool_cache(&self) {
        self.invalidate_cached_responses(TOOL_LIST_CACHE_PREFIX)
            .await;
    }

    pub(crate) async fn invalidate_prompt_cache(&self) {
        self.invalidate_cached_responses(PROMPT_LIST_CACHE_PREFIX)
            .await;
    }

    pub(crate) async fn invalidate_resource_list_cache(&self) {
        self.invalidate_cached_responses(RESOURCE_LIST_CACHE_PREFIX)
            .await;
        self.invalidate_cached_responses(RESOURCE_TEMPLATE_LIST_CACHE_PREFIX)
            .await;
    }

    pub(crate) async fn invalidate_resource_read_cache(&self, uri: &str) {
        self.invalidate_cached_responses(&resource_read_cache_prefix_for_uri(uri))
            .await;
    }

    /// [`Peer::send_request`] that sends `notifications/cancelled` if dropped before
    /// the response arrives. Never route `initialize` or `server/discover` through here.
    async fn send_request_cancel_on_drop(
        &self,
        request: ClientRequest,
    ) -> Result<ServerResult, ServiceError> {
        let handle = self
            .send_request_with_option(request, PeerRequestOptions::no_options())
            .await?;
        // The awaited future is created after the guard, so abandoning
        // this future drops the response receiver before the guard
        // queues its cancellation: a fast-failing write then reclaims
        // the tracking instead of restoring it for a dead owner.
        let mut guard = AbandonedRequestGuard::new(self, handle.id.clone());
        let result = handle.await_response().await;
        guard.disarm();
        result
    }

    /// Send one `tools/call` request and return either a final result or an MRTR
    /// `InputRequiredResult` without driving any follow-up rounds.
    pub async fn call_tool_once(
        &self,
        params: CallToolRequestParams,
    ) -> Result<CallToolResponse, ServiceError> {
        let result = self
            .send_request_cancel_on_drop(ClientRequest::CallToolRequest(CallToolRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            }))
            .await?;
        match result {
            ServerResult::CallToolResult(result) => Ok(CallToolResponse::Complete(result)),
            ServerResult::InputRequiredResult(result) => {
                Ok(CallToolResponse::InputRequired(result))
            }
            // SEP-2663 Tasks extension: the server materialized a task.
            ServerResult::CreateTaskResult(result) => Ok(CallToolResponse::Task(result)),
            other => contentless_call_tool_result(other)
                .map(CallToolResponse::Complete)
                .ok_or(ServiceError::UnexpectedResponse),
        }
    }

    /// SEP-2663 `tasks/get`: poll the current state of a task.
    pub async fn get_task(&self, params: GetTaskParams) -> Result<GetTaskResult, ServiceError> {
        let result = self
            .send_request_cancel_on_drop(ClientRequest::GetTaskRequest(GetTaskRequest::new(params)))
            .await?;
        match result {
            ServerResult::GetTaskResult(result) => Ok(result),
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    /// SEP-2663 `tasks/update`: deliver responses to outstanding in-task
    /// input requests. The acknowledgement is eventually consistent.
    pub async fn update_task(&self, params: UpdateTaskParams) -> Result<(), ServiceError> {
        let result = self
            .send_request_cancel_on_drop(ClientRequest::UpdateTaskRequest(UpdateTaskRequest::new(
                params,
            )))
            .await?;
        if is_empty_result(result) {
            Ok(())
        } else {
            Err(ServiceError::UnexpectedResponse)
        }
    }

    /// SEP-2663 `tasks/cancel`: signal intent to cancel a task. Cancellation
    /// is cooperative; the ack does not guarantee the task stops.
    pub async fn cancel_task(&self, params: CancelTaskParams) -> Result<(), ServiceError> {
        let result = self
            .send_request_cancel_on_drop(ClientRequest::CancelTaskRequest(CancelTaskRequest::new(
                params,
            )))
            .await?;
        if is_empty_result(result) {
            Ok(())
        } else {
            Err(ServiceError::UnexpectedResponse)
        }
    }

    /// SEP-2640 `skills/list`: one page of the skills the server serves.
    ///
    /// The result carries the server's cache hints but is not stored in the
    /// client response cache. A 2026-07-28 server that omits the hints is
    /// accepted, as for `list_tools`.
    ///
    /// Nothing is sent when the server has not declared the skills extension;
    /// the call fails with `-32601` instead.
    pub async fn list_skills(
        &self,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListSkillsResult, ServiceError> {
        if !self
            .peer_info()
            .is_some_and(|info| info.capabilities.supports_skills())
        {
            return Err(ServiceError::McpError(McpError::method_not_found::<
                ListSkillsRequestMethod,
            >()));
        }
        let result = self
            .send_request_cancel_on_drop(ClientRequest::ListSkillsRequest(ListSkillsRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            }))
            .await?;
        match result {
            ServerResult::ListSkillsResult(result) => Ok(result),
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    /// SEP-2640 `skills/get`: the entry for one skill. A server that does
    /// not serve the URI answers with `-32602`, passed through unchanged.
    ///
    /// Nothing is sent when the server has not declared the skills extension;
    /// the call fails with `-32601` instead.
    pub async fn get_skill(
        &self,
        params: GetSkillRequestParams,
    ) -> Result<GetSkillResult, ServiceError> {
        if !self
            .peer_info()
            .is_some_and(|info| info.capabilities.supports_skills())
        {
            return Err(ServiceError::McpError(McpError::method_not_found::<
                GetSkillRequestMethod,
            >()));
        }
        let result = self
            .send_request_cancel_on_drop(ClientRequest::GetSkillRequest(GetSkillRequest::new(
                params,
            )))
            .await?;
        match result {
            ServerResult::GetSkillResult(result) => Ok(result),
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    /// SEP-2640 `resources/directory/read`: the direct children of a
    /// directory resource.
    ///
    /// Nothing is sent when the server did not declare `directoryRead`; the
    /// call fails with `-32601` instead.
    pub async fn read_resource_directory(
        &self,
        params: ReadResourceDirectoryRequestParams,
    ) -> Result<ReadResourceDirectoryResult, ServiceError> {
        let declared = self
            .peer_info()
            .is_some_and(|info| info.capabilities.supports_directory_read());
        if !declared {
            return Err(ServiceError::McpError(McpError::method_not_found::<
                ReadResourceDirectoryRequestMethod,
            >()));
        }
        let result = self
            .send_request_cancel_on_drop(ClientRequest::ReadResourceDirectoryRequest(
                ReadResourceDirectoryRequest::new(params),
            ))
            .await?;
        match result {
            ServerResult::ListResourcesResult(result) => Ok(result),
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    /// Send one `prompts/get` request and return either a final result or an MRTR
    /// `InputRequiredResult` without driving any follow-up rounds.
    pub async fn get_prompt_once(
        &self,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResponse, ServiceError> {
        let result = self
            .send_request_cancel_on_drop(ClientRequest::GetPromptRequest(GetPromptRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            }))
            .await?;
        match result {
            ServerResult::GetPromptResult(result) => Ok(GetPromptResponse::Complete(result)),
            ServerResult::InputRequiredResult(result) => {
                Ok(GetPromptResponse::InputRequired(result))
            }
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    /// Send one `resources/read` request and return either a final result or an
    /// MRTR `InputRequiredResult` without driving any follow-up rounds.
    pub async fn read_resource_once(
        &self,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResponse, ServiceError> {
        let cache_key = resource_read_cache_key(&params);
        if let Some(key) = cache_key.as_deref()
            && let Some(ServerResult::ReadResourceResult(result)) = self.cached_response(key).await
        {
            return Ok(ReadResourceResponse::Complete(result));
        }

        let generation = self.capture_response_cache_generation().await;
        let result = self
            .send_request_cancel_on_drop(ClientRequest::ReadResourceRequest(ReadResourceRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            }))
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if let Some(key) = cache_key.as_deref()
                    && let Some(ServerResult::ReadResourceResult(result)) =
                        self.stale_cached_response_on_error(key, &error).await
                {
                    return Ok(ReadResourceResponse::Complete(result));
                }
                return Err(error);
            }
        };
        match result {
            ServerResult::ReadResourceResult(result) => {
                self.cache_result(
                    cache_key,
                    result.ttl_ms,
                    result.cache_scope,
                    generation,
                    ServerResult::ReadResourceResult(result.clone()),
                )
                .await;
                Ok(ReadResourceResponse::Complete(result))
            }
            ServerResult::InputRequiredResult(result) => {
                Ok(ReadResourceResponse::InputRequired(result))
            }
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    method!(peer_req complete CompleteRequest(CompleteRequestParams) => CompleteResult);
    method!(
        #[deprecated(
            since = "1.8.0",
            note = "Logging is deprecated by SEP-2577 and will be removed in a future release. See https://github.com/modelcontextprotocol/modelcontextprotocol/pull/2577"
        )]
        peer_req set_level SetLevelRequest(SetLevelRequestParams)
    );
    method!(peer_req get_prompt GetPromptRequest(GetPromptRequestParams) => GetPromptResult);
    method!(
        #[deprecated(
            note = "resources/subscribe is legacy-only; use Peer::listen for protocol version 2026-07-28"
        )]
        peer_req subscribe SubscribeRequest(SubscribeRequestParams)
    );
    method!(
        #[deprecated(
            note = "resources/unsubscribe is legacy-only; cancel the Subscription handle instead"
        )]
        peer_req unsubscribe UnsubscribeRequest(UnsubscribeRequestParams)
    );

    /// Send one `tools/call` request, treating MRTR and task replies as unexpected.
    pub async fn call_tool(
        &self,
        params: CallToolRequestParams,
    ) -> Result<CallToolResult, ServiceError> {
        match self.call_tool_once(params).await? {
            CallToolResponse::Complete(result) => Ok(result),
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    pub async fn list_prompts(
        &self,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListPromptsResult, ServiceError> {
        let cache_key = list_response_cache_key(PROMPT_LIST_CACHE_PREFIX, &params);
        if let Some(ServerResult::ListPromptsResult(result)) =
            self.cached_response(&cache_key).await
        {
            return Ok(result);
        }
        let generation = self.capture_response_cache_generation().await;
        let uses_cursor = request_uses_cursor(&params);
        let result = self
            .send_request_cancel_on_drop(ClientRequest::ListPromptsRequest(ListPromptsRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            }))
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if uses_cursor {
                    self.invalidate_prompt_cache().await;
                    return Err(error);
                }
                if let Some(ServerResult::ListPromptsResult(result)) = self
                    .stale_cached_response_on_error(&cache_key, &error)
                    .await
                {
                    return Ok(result);
                }
                return Err(error);
            }
        };
        match result {
            ServerResult::ListPromptsResult(result) => {
                self.cache_result(
                    Some(cache_key),
                    result.ttl_ms,
                    result.cache_scope,
                    generation,
                    ServerResult::ListPromptsResult(result.clone()),
                )
                .await;
                Ok(result)
            }
            result => Err(unexpected_typed_result::<ListPromptsResult>(
                ListPromptsRequestMethod::VALUE,
                result,
            )),
        }
    }

    pub async fn list_resources(
        &self,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourcesResult, ServiceError> {
        let cache_key = list_response_cache_key(RESOURCE_LIST_CACHE_PREFIX, &params);
        if let Some(ServerResult::ListResourcesResult(result)) =
            self.cached_response(&cache_key).await
        {
            return Ok(result);
        }
        let generation = self.capture_response_cache_generation().await;
        let uses_cursor = request_uses_cursor(&params);
        let result = self
            .send_request_cancel_on_drop(ClientRequest::ListResourcesRequest(
                ListResourcesRequest {
                    method: Default::default(),
                    params,
                    extensions: Default::default(),
                },
            ))
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if uses_cursor {
                    self.invalidate_cached_responses(RESOURCE_LIST_CACHE_PREFIX)
                        .await;
                    return Err(error);
                }
                if let Some(ServerResult::ListResourcesResult(result)) = self
                    .stale_cached_response_on_error(&cache_key, &error)
                    .await
                {
                    return Ok(result);
                }
                return Err(error);
            }
        };
        match result {
            ServerResult::ListResourcesResult(result) => {
                self.cache_result(
                    Some(cache_key),
                    result.ttl_ms,
                    result.cache_scope,
                    generation,
                    ServerResult::ListResourcesResult(result.clone()),
                )
                .await;
                Ok(result)
            }
            result => Err(unexpected_typed_result::<ListResourcesResult>(
                ListResourcesRequestMethod::VALUE,
                result,
            )),
        }
    }

    pub async fn list_resource_templates(
        &self,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourceTemplatesResult, ServiceError> {
        let cache_key = list_response_cache_key(RESOURCE_TEMPLATE_LIST_CACHE_PREFIX, &params);
        if let Some(ServerResult::ListResourceTemplatesResult(result)) =
            self.cached_response(&cache_key).await
        {
            return Ok(result);
        }
        let generation = self.capture_response_cache_generation().await;
        let uses_cursor = request_uses_cursor(&params);
        let result = self
            .send_request_cancel_on_drop(ClientRequest::ListResourceTemplatesRequest(
                ListResourceTemplatesRequest {
                    method: Default::default(),
                    params,
                    extensions: Default::default(),
                },
            ))
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if uses_cursor {
                    self.invalidate_cached_responses(RESOURCE_TEMPLATE_LIST_CACHE_PREFIX)
                        .await;
                    return Err(error);
                }
                if let Some(ServerResult::ListResourceTemplatesResult(result)) = self
                    .stale_cached_response_on_error(&cache_key, &error)
                    .await
                {
                    return Ok(result);
                }
                return Err(error);
            }
        };
        match result {
            ServerResult::ListResourceTemplatesResult(result) => {
                self.cache_result(
                    Some(cache_key),
                    result.ttl_ms,
                    result.cache_scope,
                    generation,
                    ServerResult::ListResourceTemplatesResult(result.clone()),
                )
                .await;
                Ok(result)
            }
            result => Err(unexpected_typed_result::<ListResourceTemplatesResult>(
                ListResourceTemplatesRequestMethod::VALUE,
                result,
            )),
        }
    }

    pub async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResult, ServiceError> {
        match self.read_resource_once(params).await? {
            ReadResourceResponse::Complete(result) => Ok(result),
            ReadResourceResponse::InputRequired(_) => Err(ServiceError::UnexpectedResponse),
        }
    }

    pub async fn list_tools(
        &self,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListToolsResult, ServiceError> {
        let cache_key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &params);
        if let Some(ServerResult::ListToolsResult(result)) = self.cached_response(&cache_key).await
        {
            return Ok(result);
        }
        let generation = self.capture_response_cache_generation().await;
        let uses_cursor = request_uses_cursor(&params);
        let result = self
            .send_request_cancel_on_drop(ClientRequest::ListToolsRequest(ListToolsRequest {
                method: Default::default(),
                params,
                extensions: Default::default(),
            }))
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if uses_cursor {
                    self.invalidate_tool_cache().await;
                    return Err(error);
                }
                if let Some(ServerResult::ListToolsResult(result)) = self
                    .stale_cached_response_on_error(&cache_key, &error)
                    .await
                {
                    return Ok(result);
                }
                return Err(error);
            }
        };
        match result {
            ServerResult::ListToolsResult(result) => {
                self.cache_result(
                    Some(cache_key),
                    result.ttl_ms,
                    result.cache_scope,
                    generation,
                    ServerResult::ListToolsResult(result.clone()),
                )
                .await;
                Ok(result)
            }
            result => Err(unexpected_typed_result::<ListToolsResult>(
                ListToolsRequestMethod::VALUE,
                result,
            )),
        }
    }

    method!(peer_not notify_cancelled CancelledNotification(CancelledNotificationParam));
    method!(peer_not notify_progress ProgressNotification(ProgressNotificationParam));
    method!(peer_not notify_initialized InitializedNotification);
    method!(peer_not notify_roots_list_changed RootsListChangedNotification);
}

/// Every item from a paginated list, with a cache hint covering all of its pages.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct MergedList<T> {
    pub items: Vec<T>,
    /// Milliseconds until the earliest page expires, or `None` if any page omitted `ttlMs`.
    pub ttl_ms: Option<u64>,
    /// `Private` if any page is private, otherwise `None` if any page omitted `cacheScope`.
    pub cache_scope: Option<CacheScope>,
}

/// Follows `nextCursor` from the first page to the last and merges the pages.
/// Walk every page of a paginated list, up to `max_pages`.
///
/// The spec forbids interpreting a cursor value (an empty string is a valid
/// cursor), so only an absent `nextCursor` ends the walk. A peer that keeps
/// returning one therefore needs a page cap, like the MRTR round cap.
///
/// `max_pages` bounds the pages this walk may read, so `0` reads nothing and
/// fails before the first request is sent.
async fn list_all_pages<P, Fut>(
    mut list_page: impl FnMut(Option<PaginatedRequestParams>) -> Fut,
    max_pages: usize,
) -> Result<MergedList<P::Item>, ServiceError>
where
    P: PaginatedResult,
    Fut: Future<Output = Result<P, ServiceError>>,
{
    let params = |cursor| Some(PaginatedRequestParams { meta: None, cursor });
    let expiry = |ttl_ms: Option<u64>| {
        ttl_ms.and_then(|ttl_ms| Instant::now().checked_add(Duration::from_millis(ttl_ms)))
    };

    let mut pages_read = 0;
    let mut next = || {
        pages_read += 1;
        if pages_read > max_pages {
            return Err(ServiceError::ListPaginationExceeded { max_pages });
        }
        Ok(())
    };

    next()?;
    let page = list_page(params(None)).await?;
    let mut expires_at = expiry(page.ttl_ms());
    let mut cache_scope = page.cache_scope();
    let (mut items, mut cursor) = page.into_page();
    while cursor.is_some() {
        next()?;
        let page = list_page(params(cursor)).await?;
        expires_at = expires_at
            .zip(expiry(page.ttl_ms()))
            .map(|(merged, page)| merged.min(page));
        cache_scope = match (cache_scope, page.cache_scope()) {
            (Some(CacheScope::Private), _) | (_, Some(CacheScope::Private)) => {
                Some(CacheScope::Private)
            }
            (Some(CacheScope::Public), Some(CacheScope::Public)) => Some(CacheScope::Public),
            _ => None,
        };
        let (page_items, next_cursor) = page.into_page();
        items.extend(page_items);
        cursor = next_cursor;
    }

    let ttl_ms = expires_at.map(|expires_at| {
        let remaining = expires_at.saturating_duration_since(Instant::now());
        u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)
    });
    Ok(MergedList {
        items,
        ttl_ms,
        cache_scope,
    })
}

impl Peer<RoleClient> {
    /// Like [`Peer::list_all_tools`], but returns the merged cache hint and
    /// fails with [`ServiceError::ListPaginationExceeded`] after `max_pages`
    /// pages instead of following a peer that never stops returning a cursor.
    /// A `max_pages` of `0` reads nothing and fails before sending a request.
    pub async fn list_all_tools_with_max_pages(
        &self,
        max_pages: usize,
    ) -> Result<MergedList<crate::model::Tool>, ServiceError> {
        list_all_pages(|params| self.list_tools(params), max_pages).await
    }

    /// Like [`Peer::list_all_prompts`], but returns the merged cache hint and
    /// fails with [`ServiceError::ListPaginationExceeded`] after `max_pages`
    /// pages instead of following a peer that never stops returning a cursor.
    /// A `max_pages` of `0` reads nothing and fails before sending a request.
    pub async fn list_all_prompts_with_max_pages(
        &self,
        max_pages: usize,
    ) -> Result<MergedList<crate::model::Prompt>, ServiceError> {
        list_all_pages(|params| self.list_prompts(params), max_pages).await
    }

    /// Like [`Peer::list_all_resources`], but returns the merged cache hint and
    /// fails with [`ServiceError::ListPaginationExceeded`] after `max_pages`
    /// pages instead of following a peer that never stops returning a cursor.
    /// A `max_pages` of `0` reads nothing and fails before sending a request.
    pub async fn list_all_resources_with_max_pages(
        &self,
        max_pages: usize,
    ) -> Result<MergedList<crate::model::Resource>, ServiceError> {
        list_all_pages(|params| self.list_resources(params), max_pages).await
    }

    /// Like [`Peer::list_all_skills`], but returns the merged cache hint and
    /// fails with [`ServiceError::ListPaginationExceeded`] after `max_pages`
    /// pages instead of following a peer that never stops returning a cursor.
    /// A `max_pages` of `0` reads nothing and fails before sending a request.
    pub async fn list_all_skills_with_max_pages(
        &self,
        max_pages: usize,
    ) -> Result<MergedList<crate::model::Skill>, ServiceError> {
        list_all_pages(|params| self.list_skills(params), max_pages).await
    }

    /// Like [`Peer::list_all_resource_templates`], but returns the merged cache
    /// hint and fails with [`ServiceError::ListPaginationExceeded`] after
    /// `max_pages` pages instead of following a peer that never stops returning
    /// a cursor.
    /// A `max_pages` of `0` reads nothing and fails before sending a request.
    pub async fn list_all_resource_templates_with_max_pages(
        &self,
        max_pages: usize,
    ) -> Result<MergedList<crate::model::ResourceTemplate>, ServiceError> {
        list_all_pages(|params| self.list_resource_templates(params), max_pages).await
    }

    /// Calls [`Peer<RoleClient>::list_tools`] until every page is listed, or until
    /// [`DEFAULT_LIST_ALL_MAX_PAGES`] pages have been read.
    pub async fn list_all_tools(&self) -> Result<Vec<crate::model::Tool>, ServiceError> {
        Ok(self.list_all_tools_with_cache_hint().await?.items)
    }

    /// Like [`Peer<RoleClient>::list_all_tools`], with a cache hint for the merged list.
    pub async fn list_all_tools_with_cache_hint(
        &self,
    ) -> Result<MergedList<crate::model::Tool>, ServiceError> {
        list_all_pages(|params| self.list_tools(params), DEFAULT_LIST_ALL_MAX_PAGES).await
    }

    /// Calls [`Peer<RoleClient>::list_prompts`] until every page is listed, or until
    /// [`DEFAULT_LIST_ALL_MAX_PAGES`] pages have been read.
    pub async fn list_all_prompts(&self) -> Result<Vec<crate::model::Prompt>, ServiceError> {
        Ok(self.list_all_prompts_with_cache_hint().await?.items)
    }

    /// Like [`Peer<RoleClient>::list_all_prompts`], with a cache hint for the merged list.
    pub async fn list_all_prompts_with_cache_hint(
        &self,
    ) -> Result<MergedList<crate::model::Prompt>, ServiceError> {
        list_all_pages(
            |params| self.list_prompts(params),
            DEFAULT_LIST_ALL_MAX_PAGES,
        )
        .await
    }

    /// Calls [`Peer<RoleClient>::list_resources`] until every page is listed, or until
    /// [`DEFAULT_LIST_ALL_MAX_PAGES`] pages have been read.
    pub async fn list_all_resources(&self) -> Result<Vec<crate::model::Resource>, ServiceError> {
        Ok(self.list_all_resources_with_cache_hint().await?.items)
    }

    /// Like [`Peer<RoleClient>::list_all_resources`], with a cache hint for the merged list.
    pub async fn list_all_resources_with_cache_hint(
        &self,
    ) -> Result<MergedList<crate::model::Resource>, ServiceError> {
        list_all_pages(
            |params| self.list_resources(params),
            DEFAULT_LIST_ALL_MAX_PAGES,
        )
        .await
    }

    /// Calls [`Peer<RoleClient>::list_skills`] until every page is listed, or until
    /// [`DEFAULT_LIST_ALL_MAX_PAGES`] pages have been read.
    pub async fn list_all_skills(&self) -> Result<Vec<crate::model::Skill>, ServiceError> {
        Ok(self.list_all_skills_with_cache_hint().await?.items)
    }

    /// Like [`Peer<RoleClient>::list_all_skills`], with a cache hint for the merged list.
    pub async fn list_all_skills_with_cache_hint(
        &self,
    ) -> Result<MergedList<crate::model::Skill>, ServiceError> {
        list_all_pages(
            |params| self.list_skills(params),
            DEFAULT_LIST_ALL_MAX_PAGES,
        )
        .await
    }

    /// Calls [`Peer<RoleClient>::list_resource_templates`] until every page is listed,
    /// or until [`DEFAULT_LIST_ALL_MAX_PAGES`] pages have been read.
    pub async fn list_all_resource_templates(
        &self,
    ) -> Result<Vec<crate::model::ResourceTemplate>, ServiceError> {
        Ok(self
            .list_all_resource_templates_with_cache_hint()
            .await?
            .items)
    }

    /// Like [`Peer<RoleClient>::list_all_resource_templates`], with a cache hint for the merged list.
    pub async fn list_all_resource_templates_with_cache_hint(
        &self,
    ) -> Result<MergedList<crate::model::ResourceTemplate>, ServiceError> {
        list_all_pages(
            |params| self.list_resource_templates(params),
            DEFAULT_LIST_ALL_MAX_PAGES,
        )
        .await
    }

    /// Convenient method to get completion suggestions for a prompt argument
    ///
    /// # Arguments
    /// * `prompt_name` - Name of the prompt being completed
    /// * `argument_name` - Name of the argument being completed
    /// * `current_value` - Current partial value of the argument
    /// * `context` - Optional context with previously resolved arguments
    ///
    /// # Returns
    /// CompletionInfo with suggestions for the specified prompt argument
    pub async fn complete_prompt_argument(
        &self,
        prompt_name: impl Into<String>,
        argument_name: impl Into<String>,
        current_value: impl Into<String>,
        context: Option<CompletionContext>,
    ) -> Result<CompletionInfo, ServiceError> {
        let request = CompleteRequestParams {
            meta: None,
            r#ref: Reference::for_prompt(prompt_name),
            argument: ArgumentInfo {
                name: argument_name.into(),
                value: current_value.into(),
            },
            context,
        };

        let result = self.complete(request).await?;
        Ok(result.completion)
    }

    /// Convenient method to get completion suggestions for a resource URI argument
    ///
    /// # Arguments
    /// * `uri_template` - URI template pattern being completed
    /// * `argument_name` - Name of the URI parameter being completed
    /// * `current_value` - Current partial value of the parameter
    /// * `context` - Optional context with previously resolved arguments
    ///
    /// # Returns
    /// CompletionInfo with suggestions for the specified resource URI argument
    pub async fn complete_resource_argument(
        &self,
        uri_template: impl Into<String>,
        argument_name: impl Into<String>,
        current_value: impl Into<String>,
        context: Option<CompletionContext>,
    ) -> Result<CompletionInfo, ServiceError> {
        let request = CompleteRequestParams {
            meta: None,
            r#ref: Reference::for_resource(uri_template),
            argument: ArgumentInfo {
                name: argument_name.into(),
                value: current_value.into(),
            },
            context,
        };

        let result = self.complete(request).await?;
        Ok(result.completion)
    }

    /// Simple completion for a prompt argument without context
    ///
    /// This is a convenience wrapper around `complete_prompt_argument` for
    /// simple completion scenarios that don't require context awareness.
    pub async fn complete_prompt_simple(
        &self,
        prompt_name: impl Into<String>,
        argument_name: impl Into<String>,
        current_value: impl Into<String>,
    ) -> Result<Vec<String>, ServiceError> {
        let completion = self
            .complete_prompt_argument(prompt_name, argument_name, current_value, None)
            .await?;
        Ok(completion.values)
    }

    /// Simple completion for a resource URI argument without context
    ///
    /// This is a convenience wrapper around `complete_resource_argument` for
    /// simple completion scenarios that don't require context awareness.
    pub async fn complete_resource_simple(
        &self,
        uri_template: impl Into<String>,
        argument_name: impl Into<String>,
        current_value: impl Into<String>,
    ) -> Result<Vec<String>, ServiceError> {
        let completion = self
            .complete_resource_argument(uri_template, argument_name, current_value, None)
            .await?;
        Ok(completion.values)
    }
}

impl<S> RunningService<RoleClient, S>
where
    S: Service<RoleClient>,
{
    /// Send one `tools/call` request without driving MRTR follow-up rounds.
    pub async fn call_tool_once(
        &self,
        params: CallToolRequestParams,
    ) -> Result<CallToolResponse, ServiceError> {
        self.peer.call_tool_once(params).await
    }

    /// Send one `prompts/get` request without driving MRTR follow-up rounds.
    pub async fn get_prompt_once(
        &self,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResponse, ServiceError> {
        self.peer.get_prompt_once(params).await
    }

    /// Send one `resources/read` request without driving MRTR follow-up rounds.
    pub async fn read_resource_once(
        &self,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResponse, ServiceError> {
        self.peer.read_resource_once(params).await
    }

    /// High-level `tools/call` helper that automatically fulfils SEP-2322
    /// `input_required` rounds through the local [`ClientHandler`](crate::ClientHandler) service.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InputRequiredRoundsExceeded`] if the peer does
    /// not produce a final [`CallToolResult`] within the default MRTR round cap.
    /// Other transport, protocol, and local input-handler errors are propagated.
    pub async fn call_tool(
        &self,
        params: CallToolRequestParams,
    ) -> Result<CallToolResult, ServiceError> {
        self.call_tool_with_mrtr_max_rounds(params, DEFAULT_MRTR_MAX_ROUNDS)
            .await
    }

    /// Same as [`Self::call_tool`], with an explicit MRTR round cap.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InputRequiredRoundsExceeded`] once `max_rounds`
    /// `input_required` responses have been driven without receiving a final
    /// [`CallToolResult`]. Other transport, protocol, and local input-handler
    /// errors are propagated.
    pub async fn call_tool_with_mrtr_max_rounds(
        &self,
        mut params: CallToolRequestParams,
        max_rounds: usize,
    ) -> Result<CallToolResult, ServiceError> {
        let mut state_only_rounds = 0usize;
        for round in 0..max_rounds {
            match self.peer.call_tool_once(params.clone()).await? {
                CallToolResponse::Complete(result) => return Ok(result),
                CallToolResponse::InputRequired(result) => {
                    let (input_responses, request_state) = self
                        .prepare_mrtr_retry(result, &mut state_only_rounds, round, max_rounds)
                        .await?;
                    params.input_responses = input_responses;
                    params.request_state = request_state;
                }
                // SEP-2663: this helper does not drive the task polling
                // lifecycle. Callers that declare the tasks extension
                // capability should use `call_tool_once` and poll `tasks/get`.
                CallToolResponse::Task(_) => return Err(ServiceError::UnexpectedResponse),
            }
        }
        Err(ServiceError::InputRequiredRoundsExceeded { max_rounds })
    }

    /// High-level `prompts/get` helper that automatically fulfils SEP-2322
    /// `input_required` rounds through the local [`ClientHandler`](crate::ClientHandler) service.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InputRequiredRoundsExceeded`] if the peer does
    /// not produce a final [`GetPromptResult`] within the default MRTR round cap.
    /// Other transport, protocol, and local input-handler errors are propagated.
    pub async fn get_prompt(
        &self,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResult, ServiceError> {
        self.get_prompt_with_mrtr_max_rounds(params, DEFAULT_MRTR_MAX_ROUNDS)
            .await
    }

    /// Same as [`Self::get_prompt`], with an explicit MRTR round cap.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InputRequiredRoundsExceeded`] once `max_rounds`
    /// `input_required` responses have been driven without receiving a final
    /// [`GetPromptResult`]. Other transport, protocol, and local input-handler
    /// errors are propagated.
    pub async fn get_prompt_with_mrtr_max_rounds(
        &self,
        mut params: GetPromptRequestParams,
        max_rounds: usize,
    ) -> Result<GetPromptResult, ServiceError> {
        let mut state_only_rounds = 0usize;
        for round in 0..max_rounds {
            match self.peer.get_prompt_once(params.clone()).await? {
                GetPromptResponse::Complete(result) => return Ok(result),
                GetPromptResponse::InputRequired(result) => {
                    let (input_responses, request_state) = self
                        .prepare_mrtr_retry(result, &mut state_only_rounds, round, max_rounds)
                        .await?;
                    params.input_responses = input_responses;
                    params.request_state = request_state;
                }
            }
        }
        Err(ServiceError::InputRequiredRoundsExceeded { max_rounds })
    }

    /// High-level `resources/read` helper that automatically fulfils SEP-2322
    /// `input_required` rounds through the local [`ClientHandler`](crate::ClientHandler) service.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InputRequiredRoundsExceeded`] if the peer does
    /// not produce a final [`ReadResourceResult`] within the default MRTR round
    /// cap. Other transport, protocol, and local input-handler errors are
    /// propagated.
    pub async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResult, ServiceError> {
        self.read_resource_with_mrtr_max_rounds(params, DEFAULT_MRTR_MAX_ROUNDS)
            .await
    }

    /// Same as [`Self::read_resource`], with an explicit MRTR round cap.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InputRequiredRoundsExceeded`] once `max_rounds`
    /// `input_required` responses have been driven without receiving a final
    /// [`ReadResourceResult`]. Other transport, protocol, and local input-handler
    /// errors are propagated.
    pub async fn read_resource_with_mrtr_max_rounds(
        &self,
        mut params: ReadResourceRequestParams,
        max_rounds: usize,
    ) -> Result<ReadResourceResult, ServiceError> {
        let mut state_only_rounds = 0usize;
        for round in 0..max_rounds {
            match self.peer.read_resource_once(params.clone()).await? {
                ReadResourceResponse::Complete(result) => return Ok(result),
                ReadResourceResponse::InputRequired(result) => {
                    let (input_responses, request_state) = self
                        .prepare_mrtr_retry(result, &mut state_only_rounds, round, max_rounds)
                        .await?;
                    params.input_responses = input_responses;
                    params.request_state = request_state;
                }
            }
        }
        Err(ServiceError::InputRequiredRoundsExceeded { max_rounds })
    }

    async fn prepare_mrtr_retry(
        &self,
        result: InputRequiredResult,
        state_only_rounds: &mut usize,
        round: usize,
        max_rounds: usize,
    ) -> Result<(Option<InputResponses>, Option<String>), ServiceError> {
        let had_input_requests = result
            .input_requests
            .as_ref()
            .is_some_and(|requests| !requests.is_empty());
        if !had_input_requests && result.request_state.is_none() {
            return Err(ServiceError::UnexpectedResponse);
        }
        if round + 1 == max_rounds {
            return Err(ServiceError::InputRequiredRoundsExceeded { max_rounds });
        }

        let responses = self
            .fulfill_input_requests(result.input_requests.unwrap_or_default())
            .await?;
        if had_input_requests {
            *state_only_rounds = 0;
        } else {
            Self::sleep_state_only_round(*state_only_rounds).await;
            *state_only_rounds += 1;
        }

        Ok((
            (!responses.is_empty()).then_some(responses),
            result.request_state,
        ))
    }

    async fn fulfill_input_requests(
        &self,
        requests: crate::model::InputRequests,
    ) -> Result<InputResponses, ServiceError> {
        let responses = futures::future::try_join_all(
            requests
                .into_iter()
                .map(|(key, request)| self.fulfill_input_request(key, request)),
        )
        .await?;
        Ok(responses.into_iter().collect())
    }

    async fn fulfill_input_request(
        &self,
        key: String,
        request: InputRequest,
    ) -> Result<(String, serde_json::Value), ServiceError> {
        let response = match request {
            InputRequest::CreateMessage(request) => {
                let mut request = ServerRequest::CreateMessageRequest(request);
                let context = self.input_request_context(&key, &mut request);
                match self
                    .service
                    .handle_request(request, context)
                    .await
                    .map_err(ServiceError::McpError)?
                {
                    ClientResult::CreateMessageResult(result) => {
                        serde_json::to_value(result).map_err(Self::serde_to_service_error)?
                    }
                    _ => return Err(ServiceError::UnexpectedResponse),
                }
            }
            InputRequest::Elicitation(request) => {
                let mut request = ServerRequest::ElicitRequest(request);
                let context = self.input_request_context(&key, &mut request);
                match self
                    .service
                    .handle_request(request, context)
                    .await
                    .map_err(ServiceError::McpError)?
                {
                    ClientResult::ElicitResult(result) => {
                        serde_json::to_value(result).map_err(Self::serde_to_service_error)?
                    }
                    _ => return Err(ServiceError::UnexpectedResponse),
                }
            }
            InputRequest::ListRoots(request) => {
                let mut request = ServerRequest::ListRootsRequest(request);
                let context = self.input_request_context(&key, &mut request);
                match self
                    .service
                    .handle_request(request, context)
                    .await
                    .map_err(ServiceError::McpError)?
                {
                    ClientResult::ListRootsResult(result) => {
                        serde_json::to_value(result).map_err(Self::serde_to_service_error)?
                    }
                    _ => return Err(ServiceError::UnexpectedResponse),
                }
            }
        };
        Ok((key, response))
    }

    fn input_request_context<T>(&self, key: &str, request: &mut T) -> RequestContext<RoleClient>
    where
        T: GetMeta<Metadata = crate::model::RequestMetaObject> + GetExtensions,
    {
        let mut meta = Default::default();
        let mut extensions = Default::default();
        std::mem::swap(&mut meta, request.get_meta_mut());
        std::mem::swap(&mut extensions, request.extensions_mut());
        RequestContext {
            ct: tokio_util::sync::CancellationToken::new(),
            id: NumberOrString::String(Arc::from(key)),
            peer: self.peer.clone(),
            meta,
            extensions,
        }
    }

    async fn sleep_state_only_round(state_only_rounds: usize) {
        let millis = (50u64.saturating_mul(1_u64 << state_only_rounds.min(3))).min(250);
        tokio::time::sleep(Duration::from_millis(millis)).await;
    }

    fn serde_to_service_error(error: serde_json::Error) -> ServiceError {
        ServiceError::McpError(ErrorData::internal_error(
            format!("failed to serialize MRTR input response: {error}"),
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn server_cancellation_retires_subscription_responder() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for (discover, version) in [
                    (false, ProtocolVersion::V_2026_07_28),
                    (true, ProtocolVersion::V_2026_07_28),
                    (true, ProtocolVersion::V_2025_11_25),
                ] {
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        check_subscription_cancellation(discover, version),
                    )
                    .await
                    .expect("subscription cancellation timed out");
                }
            })
            .await;
    }

    /// Abandoning `listen_with_capacity` after its buffer overflowed but
    /// before it returned a `Subscription` must retire the lagged markers:
    /// no handle remains to retry a best-effort cancellation that could not
    /// be queued or delivered.
    #[tokio::test]
    async fn dropped_pending_subscription_retires_lagged_markers() {
        use crate::model::PingRequest;

        let (peer, _outbound) =
            Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let handle = peer
            .send_cancellable_request(
                PingRequest {
                    method: Default::default(),
                    extensions: Default::default(),
                }
                .into(),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        let id = handle.id.clone();
        // Simulate overflow before acknowledgment: the waiter was notified
        // and removed, the lagged marker is unfinished, and the in-flight
        // marker remains because both cancellations hit a full queue.
        peer.state.insert_lagged(id.clone(), false);
        peer.state.lock_in_flight().insert(id.clone());

        drop(PendingSubscriptionRequest::new(handle));

        assert_eq!(
            peer.state.lagged_state(&id),
            Some(true),
            "dropped establishment guard left the lagged subscription unfinished"
        );
        assert!(
            !peer.state.lock_in_flight().contains(&id),
            "dropped establishment guard retained in-flight tracking"
        );
    }

    /// A lagged subscription dropped on a plain thread (no current Tokio
    /// runtime) must still queue its cancellation through the peer's
    /// outbound channel while the lagged marker authorizes it, instead of
    /// clearing the markers without attempting a notification.
    #[test]
    fn lagged_drop_without_runtime_queues_cancellation() {
        let (peer, mut outbound) =
            Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let id = RequestId::Number(7);
        peer.state.insert_lagged(id.clone(), false);
        peer.state.lock_in_flight().insert(id.clone());

        let peer_for_thread = peer.clone();
        let id_for_thread = id.clone();
        std::thread::spawn(move || {
            retire_lagged_subscription(&peer_for_thread, &id_for_thread);
        })
        .join()
        .unwrap();

        assert!(
            matches!(
                outbound.try_recv(),
                Ok(PeerSinkMessage::Notification {
                    only_if_in_flight: true,
                    ..
                })
            ),
            "lagged drop without a runtime did not queue a cancellation"
        );
        assert_eq!(
            peer.state.lagged_state(&id),
            Some(true),
            "queued lagged cancellation lost its authorizing marker"
        );
    }

    /// A lagged subscription dropped under an entered but idle
    /// current-thread runtime must queue its cancellation immediately
    /// through the runtime-independent outbound channel, not spawn a
    /// cleanup future the idle runtime may never poll.
    #[test]
    fn lagged_drop_under_idle_runtime_queues_cancellation() {
        let (peer, mut outbound) =
            Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let id = RequestId::Number(8);
        peer.state.insert_lagged(id.clone(), false);
        peer.state.lock_in_flight().insert(id.clone());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        {
            let _entered = runtime.enter();
            retire_lagged_subscription(&peer, &id);
            assert!(
                matches!(
                    outbound.try_recv(),
                    Ok(PeerSinkMessage::Notification {
                        only_if_in_flight: true,
                        ..
                    })
                ),
                "lagged drop under an idle runtime did not queue a cancellation"
            );
        }
        drop(runtime);
        assert_eq!(peer.state.lagged_state(&id), Some(true));
    }

    /// When the outbound queue is full, lagged retirement falls back to a
    /// spawned awaited cancellation. If that runtime shuts down before
    /// polling the task, dropping the unpolled future must still reclaim
    /// the lagged marker instead of retaining it until service shutdown.
    #[test]
    fn unpolled_lagged_reclaim_task_reclaims_marker_on_runtime_drop() {
        let (peer, _outbound) =
            Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let id = RequestId::Number(9);
        peer.state.insert_lagged(id.clone(), false);
        peer.state.lock_in_flight().insert(id.clone());
        // Fill the outbound queue so the immediate cancellation cannot be
        // queued and retirement takes the spawned fallback path.
        let mut filler = 1000;
        while peer.try_cancel_request(RequestId::Number(filler), None) {
            filler += 1;
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        {
            let _entered = runtime.enter();
            retire_lagged_subscription(&peer, &id);
        }
        // The current-thread runtime never polled the fallback task;
        // dropping it discards the unpolled future.
        drop(runtime);

        assert_eq!(
            peer.state.lagged_state(&id),
            None,
            "unpolled lagged-reclaim task retained the lagged marker"
        );
    }

    /// No-runtime lagged retirement with a full outbound queue must
    /// serialize its marker removal with failed-cancel restoration
    /// under the responses lock: a failure handler that already read
    /// `Some(false)` reinserts the in-flight ID under that lock, and
    /// retirement running inside the same window would leave the
    /// restored ID orphaned with no lagged marker and no owner.
    #[test]
    fn no_runtime_lagged_retirement_serializes_with_failure_restore() {
        let (peer, _outbound) =
            Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let id = RequestId::Number(10);
        peer.state.insert_lagged(id.clone(), false);
        peer.state.lock_in_flight().insert(id.clone());
        // Fill the outbound queue so retirement cannot queue a
        // cancellation and takes the no-runtime removal path.
        let mut filler = 1000;
        while peer.try_cancel_request(RequestId::Number(filler), None) {
            filler += 1;
        }
        // Hold the responses lock as a failure handler mid-restore:
        // it has read `Some(false)` and is about to reinsert the ID.
        let responses = peer.state.lock();
        assert_eq!(peer.state.lagged_state(&id), Some(false));
        let peer_for_thread = peer.clone();
        let id_for_thread = id.clone();
        let retire = std::thread::spawn(move || {
            retire_lagged_subscription(&peer_for_thread, &id_for_thread);
        });
        std::thread::sleep(Duration::from_millis(200));
        // The handler restores tracking, then releases the lock.
        peer.state.lock_in_flight().insert(id.clone());
        drop(responses);
        retire.join().unwrap();
        assert_eq!(
            peer.state.lagged_state(&id),
            None,
            "no-runtime lagged retirement retained the lagged marker"
        );
        assert!(
            !peer.state.lock_in_flight().contains(&id),
            "failure restore left an orphan in-flight ID after lagged retirement"
        );
    }

    async fn check_subscription_cancellation(discover: bool, version: ProtocolVersion) {
        use crate::model::{
            GetMeta, PingRequest, ServerInfo, SubscriptionsAcknowledgedNotification,
            SubscriptionsAcknowledgedNotificationParams,
        };

        let (server_transport, client_transport) = tokio::io::duplex(4096);
        let mut server =
            crate::transport::IntoTransport::<RoleServer, _, _>::into_transport(server_transport);
        let info = ServerInfo {
            protocol_version: version.clone(),
            ..Default::default()
        };
        let client = if discover {
            let (client, ()) = tokio::join!(
                serve_client_with_lifecycle(
                    (),
                    client_transport,
                    ClientLifecycleMode::Discover {
                        preferred_versions: vec![version.clone()]
                    }
                ),
                async {
                    let Some(ClientJsonRpcMessage::Request(request)) = server.receive().await
                    else {
                        panic!("expected discover request");
                    };
                    assert!(matches!(request.request, ClientRequest::DiscoverRequest(_)));
                    server
                        .send(ServerJsonRpcMessage::response(
                            ServerResult::DiscoverResult(DiscoverResult::new(
                                vec![version],
                                info.capabilities,
                            )),
                            request.id,
                        ))
                        .await
                        .unwrap();
                }
            );
            client.unwrap()
        } else {
            super::super::serve_directly::<RoleClient, _, _, _, _>(
                (),
                client_transport,
                Some(info.into()),
            )
        };
        let filter = SubscriptionFilter::default();
        let (subscription, ()) = tokio::join!(client.listen(filter.clone()), async {
            let Some(ClientJsonRpcMessage::Request(request)) = server.receive().await else {
                panic!("expected listen request");
            };
            assert!(matches!(
                request.request,
                ClientRequest::SubscriptionsListenRequest(_)
            ));
            let mut ack: ServerNotification = SubscriptionsAcknowledgedNotification::new(
                SubscriptionsAcknowledgedNotificationParams::new(filter),
            )
            .into();
            ack.get_meta_mut().set_subscription_id(request.id);
            server
                .send(ServerJsonRpcMessage::notification(ack))
                .await
                .unwrap();
        });
        let mut subscription = subscription.unwrap();
        let id = subscription.id().clone();
        let mut ordinary = client
            .send_cancellable_request(
                PingRequest {
                    method: Default::default(),
                    extensions: Default::default(),
                }
                .into(),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Request(_))
        ));
        for unknown in [
            ordinary.id.clone(),
            RequestId::String(id.to_string().into()),
            RequestId::String("unknown".into()),
        ] {
            server
                .send(ServerJsonRpcMessage::notification(
                    CancelledNotification::new(CancelledNotificationParam::new(
                        Some(unknown),
                        None,
                    ))
                    .into(),
                ))
                .await
                .unwrap();
        }
        server
            .send(ServerJsonRpcMessage::request(
                PingRequest {
                    method: Default::default(),
                    extensions: Default::default(),
                }
                .into(),
                RequestId::String("before-cancellation".into()),
            ))
            .await
            .unwrap();
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Response(_) | ClientJsonRpcMessage::Error(_))
        ));
        assert!(matches!(
            subscription.request.as_mut().unwrap().rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            ordinary.rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            subscription.notifications.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        server
            .send(ServerJsonRpcMessage::notification(
                CancelledNotification::new(CancelledNotificationParam::new(
                    Some(id.clone()),
                    Some("subscription ended".to_owned()),
                ))
                .into(),
            ))
            .await
            .unwrap();
        // Ordered input makes the ping reply a barrier for cancellation handling.
        server
            .send(ServerJsonRpcMessage::request(
                PingRequest {
                    method: Default::default(),
                    extensions: Default::default(),
                }
                .into(),
                RequestId::String("after-cancellation".into()),
            ))
            .await
            .unwrap();
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Response(_) | ClientJsonRpcMessage::Error(_))
        ));
        assert!(
            matches!(
                subscription.request.as_mut().unwrap().rx.try_recv(),
                Ok(Err(ServiceError::Cancelled { .. }))
            ),
            "the outbound responder must retire without a final response or disconnect"
        );
        assert!(subscription.next().await.unwrap().is_none());
        assert!(matches!(
            subscription.end(),
            Some(SubscriptionEnd::Cancelled)
        ));
        assert!(client.peer().subscription_sender(&id).is_none());
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::empty(()),
                ordinary.id.clone(),
            ))
            .await
            .unwrap();
        assert!(ordinary.await_response().await.is_ok());

        // Raw listen requests also retire, even without a registered notification channel.
        let raw = client
            .send_cancellable_request(
                ClientRequest::SubscriptionsListenRequest(SubscriptionsListenRequest::new(
                    SubscriptionsListenRequestParams::new(SubscriptionFilter::default()),
                )),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Request(_))
        ));
        server
            .send(ServerJsonRpcMessage::notification(
                CancelledNotification::new(CancelledNotificationParam::new(
                    Some(raw.id.clone()),
                    None,
                ))
                .into(),
            ))
            .await
            .unwrap();
        assert!(matches!(
            raw.await_response().await,
            Err(ServiceError::Cancelled { .. })
        ));
        client.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn auto_startup_falls_back_when_discover_is_ignored() {
        use crate::model::{InitializeResult, ServerCapabilities};

        tokio::task::LocalSet::new()
            .run_until(async {
                let (server_transport, client_transport) = tokio::io::duplex(4096);
                let mut server =
                    crate::transport::IntoTransport::<RoleServer, _, _>::into_transport(
                        server_transport,
                    );
                let server_task = tokio::task::spawn_local(async move {
                    let ClientJsonRpcMessage::Request(discover) =
                        server.receive().await.expect("expected discover request")
                    else {
                        panic!("expected discover request");
                    };
                    assert!(matches!(
                        discover.request,
                        ClientRequest::DiscoverRequest(_)
                    ));

                    let ClientJsonRpcMessage::Request(initialize) =
                        server.receive().await.expect("expected initialize request")
                    else {
                        panic!("expected initialize request");
                    };
                    assert!(matches!(
                        initialize.request,
                        ClientRequest::InitializeRequest(_)
                    ));
                    server
                        .send(ServerJsonRpcMessage::response(
                            ServerResult::InitializeResult(InitializeResult::new(
                                ServerCapabilities::default(),
                            )),
                            initialize.id,
                        ))
                        .await
                        .expect("send initialize response");
                    assert!(matches!(
                        server.receive().await,
                        Some(ClientJsonRpcMessage::Notification(_))
                    ));
                });

                let client_transport =
                    crate::transport::IntoTransport::<RoleClient, _, _>::into_transport(
                        client_transport,
                    );
                let client = serve_client_with_ct_inner(
                    (),
                    client_transport,
                    ClientLifecycleMode::Auto {
                        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                        legacy_version: Some(ProtocolVersion::V_2025_11_25),
                    },
                    CancellationToken::new(),
                    Duration::from_millis(25),
                )
                .await
                .expect("auto client should fall back after discover timeout");
                client.cancel().await.expect("cancel client");
                server_task.await.expect("server task");
            })
            .await;
    }

    fn disconnected_peer() -> Peer<RoleClient> {
        let (peer, receiver) =
            Peer::<RoleClient>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        drop(receiver);
        peer
    }

    fn tools_result(ttl_ms: Option<u64>, cache_scope: Option<CacheScope>) -> ListToolsResult {
        let mut result = ListToolsResult::with_all_items(Vec::new());
        result.ttl_ms = ttl_ms;
        result.cache_scope = cache_scope;
        result
    }

    #[tokio::test]
    async fn fresh_cached_page_is_served_without_transport_io() {
        let peer = disconnected_peer();
        let params = None::<PaginatedRequestParams>;
        let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &params);
        let expected = tools_result(Some(5_000), Some(CacheScope::Public));
        peer.cache_response(
            key,
            ServerResult::ListToolsResult(expected.clone()),
            expected.ttl_ms,
            expected.cache_scope,
        )
        .await;

        let served = peer.list_tools(params).await.unwrap();
        assert_eq!(
            ListToolsResult {
                ttl_ms: expected.ttl_ms,
                ..served
            },
            expected
        );
    }

    #[tokio::test]
    async fn cache_hit_and_miss_can_share_a_read_lock() {
        use std::{pin::pin, task::Poll};

        let peer = disconnected_peer();
        peer.set_response_cache_config(
            ClientCacheConfig::default().with_serve_stale_on_error(false),
        )
        .await;
        let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &None);
        let result = tools_result(Some(60_000), Some(CacheScope::Public));
        peer.cache_response(
            key.clone(),
            ServerResult::ListToolsResult(result.clone()),
            result.ttl_ms,
            result.cache_scope,
        )
        .await;

        let _read_guard = peer.response_cache.read().await;
        assert!(matches!(
            futures::poll!(pin!(peer.cached_response(&key))),
            Poll::Ready(Some(ServerResult::ListToolsResult(_)))
        ));
        assert!(matches!(
            futures::poll!(pin!(peer.cached_response("missing"))),
            Poll::Ready(None)
        ));
    }

    #[tokio::test]
    async fn cached_page_reports_the_time_left_until_expiry() {
        let peer = disconnected_peer();
        let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &None);
        peer.cache_response(
            key,
            ServerResult::ListToolsResult(tools_result(Some(5_000), Some(CacheScope::Public))),
            Some(5_000),
            Some(CacheScope::Public),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let ttl_ms = peer.list_tools(None).await.unwrap().ttl_ms.unwrap();
        assert!(ttl_ms <= 4_980, "ttl_ms = {ttl_ms}");
    }

    #[tokio::test]
    async fn cached_page_without_ttl_stays_without_ttl() {
        let peer = disconnected_peer();
        peer.set_response_cache_config(
            ClientCacheConfig::default().with_default_ttl(Duration::from_secs(5)),
        )
        .await;
        let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &None);
        peer.cache_response(
            key,
            ServerResult::ListToolsResult(tools_result(None, Some(CacheScope::Public))),
            None,
            Some(CacheScope::Public),
        )
        .await;

        assert_eq!(peer.list_tools(None).await.unwrap().ttl_ms, None);
    }

    #[tokio::test]
    async fn expired_entry_falls_through_to_the_transport() {
        let peer = disconnected_peer();
        peer.set_response_cache_config(
            ClientCacheConfig::default().with_serve_stale_on_error(false),
        )
        .await;
        let params = None::<PaginatedRequestParams>;
        let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &params);
        peer.cache_response(
            key,
            ServerResult::ListToolsResult(tools_result(Some(1), Some(CacheScope::Public))),
            Some(1),
            Some(CacheScope::Public),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(5)).await;

        assert!(matches!(
            peer.list_tools(params).await,
            Err(ServiceError::TransportClosed)
        ));
    }

    #[tokio::test]
    async fn private_entries_are_isolated_between_authorization_partitions() {
        let peer = disconnected_peer();
        let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &None);

        peer.set_response_cache_config(
            ClientCacheConfig::default().with_private_partition("auth-a"),
        )
        .await;
        peer.cache_response(
            key.clone(),
            ServerResult::ListToolsResult(tools_result(Some(5_000), Some(CacheScope::Private))),
            Some(5_000),
            Some(CacheScope::Private),
        )
        .await;
        assert!(peer.cached_response(&key).await.is_some());

        // Switching to a different authorization context must not expose the
        // first partition's private entry.
        peer.set_response_cache_config(
            ClientCacheConfig::default().with_private_partition("auth-b"),
        )
        .await;
        assert!(peer.cached_response(&key).await.is_none());
    }

    #[tokio::test]
    async fn list_change_notification_discards_every_cached_page() {
        let peer = disconnected_peer();
        for cursor in [None, Some("page-a".into()), Some("page-b".into())] {
            let params =
                cursor.map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
            let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &params);
            peer.cache_response(
                key,
                ServerResult::ListToolsResult(tools_result(Some(5_000), Some(CacheScope::Public))),
                Some(5_000),
                Some(CacheScope::Public),
            )
            .await;
        }

        peer.invalidate_tool_cache().await;

        for cursor in [None, Some("page-a".into()), Some("page-b".into())] {
            let params =
                cursor.map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
            let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &params);
            assert!(peer.cached_response(&key).await.is_none());
        }
    }

    #[tokio::test]
    async fn expired_entry_is_served_when_refetch_fails() {
        let peer = disconnected_peer();
        let params = None::<PaginatedRequestParams>;
        let key = list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &params);
        let expected = tools_result(Some(1), Some(CacheScope::Public));
        peer.cache_response(
            key,
            ServerResult::ListToolsResult(expected.clone()),
            Some(1),
            Some(CacheScope::Public),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(5)).await;

        assert_eq!(
            peer.list_tools(params).await.unwrap(),
            ListToolsResult {
                ttl_ms: Some(0),
                ..expected
            }
        );
    }

    #[tokio::test]
    async fn discover_serves_a_fresh_cached_response_without_transport_io() {
        let peer = disconnected_peer();
        let meta = RequestMetaObject::default();
        let key = discover_cache_key();
        let expected = DiscoverResult::new(vec![ProtocolVersion::default()], Default::default())
            .with_server_info(crate::model::Implementation::from_build_env())
            .with_ttl_ms(5_000)
            .with_cache_scope(CacheScope::Public);
        peer.cache_response(
            key,
            ServerResult::DiscoverResult(expected.clone()),
            Some(5_000),
            Some(CacheScope::Public),
        )
        .await;

        let served = peer.discover(meta).await.unwrap();
        assert_eq!(
            DiscoverResult {
                ttl_ms: expected.ttl_ms,
                ..served
            },
            expected
        );
    }

    /// Caches a chain of tool pages, linked by cursors `page-1`, `page-2`, ...
    async fn cache_tool_pages(
        peer: &Peer<RoleClient>,
        pages: &[(Option<u64>, Option<CacheScope>)],
    ) {
        for (index, &(ttl_ms, cache_scope)) in pages.iter().enumerate() {
            let cursor = (index > 0).then(|| format!("page-{index}"));
            let params = Some(PaginatedRequestParams { meta: None, cursor });
            let mut page = tools_result(ttl_ms, cache_scope);
            page.tools = vec![crate::model::Tool::new(
                format!("tool-{index}"),
                "",
                Arc::new(Default::default()),
            )];
            page.next_cursor = (index + 1 < pages.len()).then(|| format!("page-{}", index + 1));
            peer.cache_response(
                list_response_cache_key(TOOL_LIST_CACHE_PREFIX, &params),
                ServerResult::ListToolsResult(page),
                ttl_ms.or(Some(5_000)),
                cache_scope,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn merged_list_collects_items_from_every_page() {
        let peer = disconnected_peer();
        let hint = (Some(5_000), Some(CacheScope::Public));
        cache_tool_pages(&peer, &[hint, hint, hint]).await;

        let names: Vec<_> = peer
            .list_all_tools_with_cache_hint()
            .await
            .unwrap()
            .items
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, ["tool-0", "tool-1", "tool-2"]);
    }

    #[tokio::test]
    async fn merged_ttl_is_the_earliest_page_expiry() {
        let peer = disconnected_peer();
        let public = Some(CacheScope::Public);
        cache_tool_pages(&peer, &[(Some(5_000), public), (Some(1_000), public)]).await;

        let ttl_ms = peer
            .list_all_tools_with_cache_hint()
            .await
            .unwrap()
            .ttl_ms
            .unwrap();
        assert!((900..=1_000).contains(&ttl_ms), "ttl_ms = {ttl_ms}");
    }

    #[tokio::test]
    async fn merged_ttl_is_absent_when_any_page_omits_it() {
        let peer = disconnected_peer();
        let public = Some(CacheScope::Public);
        cache_tool_pages(&peer, &[(Some(5_000), public), (None, public)]).await;

        let merged = peer.list_all_tools_with_cache_hint().await.unwrap();
        assert_eq!(merged.ttl_ms, None);
    }

    #[tokio::test]
    async fn merged_scope_is_public_when_every_page_is_public() {
        let peer = disconnected_peer();
        let hint = (Some(5_000), Some(CacheScope::Public));
        cache_tool_pages(&peer, &[hint, hint]).await;

        let merged = peer.list_all_tools_with_cache_hint().await.unwrap();
        assert_eq!(merged.cache_scope, Some(CacheScope::Public));
    }

    #[tokio::test]
    async fn merged_scope_is_private_when_any_page_is_private() {
        let peer = disconnected_peer();
        cache_tool_pages(
            &peer,
            &[
                (Some(5_000), Some(CacheScope::Public)),
                (Some(5_000), Some(CacheScope::Private)),
            ],
        )
        .await;

        let merged = peer.list_all_tools_with_cache_hint().await.unwrap();
        assert_eq!(merged.cache_scope, Some(CacheScope::Private));
    }

    #[tokio::test]
    async fn custom_page_cap_keeps_the_cache_hint() {
        let peer = disconnected_peer();
        let hint = (Some(5_000), Some(CacheScope::Private));
        cache_tool_pages(&peer, &[hint, hint]).await;

        let merged = peer.list_all_tools_with_max_pages(8).await.unwrap();
        assert_eq!(merged.items.len(), 2);
        assert_eq!(merged.cache_scope, Some(CacheScope::Private));
        assert!(merged.ttl_ms.is_some());
    }

    #[tokio::test]
    async fn custom_page_cap_still_stops_the_walk() {
        let peer = disconnected_peer();
        let hint = (Some(5_000), Some(CacheScope::Public));
        cache_tool_pages(&peer, &[hint, hint, hint]).await;

        let result = peer.list_all_tools_with_max_pages(2).await;
        assert!(
            matches!(
                result,
                Err(ServiceError::ListPaginationExceeded { max_pages: 2 })
            ),
            "expected the cap, got {result:?}"
        );
    }

    #[tokio::test]
    async fn zero_page_cap_reads_nothing() {
        // A disconnected peer fails any request with TransportClosed, so seeing
        // the cap means the walk returned before it sent one.
        let peer = disconnected_peer();

        let result = peer.list_all_tools_with_max_pages(0).await;
        assert!(
            matches!(
                result,
                Err(ServiceError::ListPaginationExceeded { max_pages: 0 })
            ),
            "expected the zero cap, got {result:?}"
        );
    }

    #[tokio::test]
    async fn merged_scope_is_private_when_another_page_omits_it() {
        for scopes in [
            [Some(CacheScope::Private), None],
            [None, Some(CacheScope::Private)],
        ] {
            let peer = disconnected_peer();
            let pages = scopes.map(|scope| (Some(5_000), scope));
            cache_tool_pages(&peer, &pages).await;

            let merged = peer.list_all_tools_with_cache_hint().await.unwrap();
            assert_eq!(merged.cache_scope, Some(CacheScope::Private), "{scopes:?}");
        }
    }

    #[tokio::test]
    async fn merged_scope_is_absent_when_any_page_omits_it() {
        let peer = disconnected_peer();
        cache_tool_pages(
            &peer,
            &[(Some(5_000), Some(CacheScope::Public)), (Some(5_000), None)],
        )
        .await;

        let merged = peer.list_all_tools_with_cache_hint().await.unwrap();
        assert_eq!(merged.cache_scope, None);
    }
}

#[cfg(test)]
mod enforce_peer_request_tests {
    use super::*;
    use crate::model::{
        CreateMessageRequest, CreateMessageRequestParams, CustomRequest, ElicitRequest,
        ElicitRequestParams, ListRootsRequest, PingRequest, SamplingMessage, ServerCapabilities,
    };

    fn server_info(version: ProtocolVersion) -> ServerPeerInfo {
        ServerPeerInfo::new(version, ServerCapabilities::default())
    }

    #[expect(
        deprecated,
        reason = "Sampling is deprecated by SEP-2577 but is still a ServerRequest variant"
    )]
    fn sampling() -> ServerRequest {
        ServerRequest::CreateMessageRequest(CreateMessageRequest::new(
            CreateMessageRequestParams::new(vec![SamplingMessage::user_text("hi")], 16),
        ))
    }

    fn enforce_on(version: ProtocolVersion, request: &ServerRequest) -> Result<(), ErrorData> {
        RoleClient::enforce_peer_request(request, Some(&server_info(version)))
    }

    #[test]
    fn rejects_ping_on_2026_07_28_with_method_not_found() {
        let request = ServerRequest::PingRequest(PingRequest::default());
        let error = enforce_on(ProtocolVersion::V_2026_07_28, &request).unwrap_err();
        assert_eq!(
            error,
            ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "ping", None)
        );
    }

    #[test]
    fn rejects_sampling_on_2026_07_28_with_method_not_found() {
        let error = enforce_on(ProtocolVersion::V_2026_07_28, &sampling()).unwrap_err();
        assert_eq!(
            error,
            ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "sampling/createMessage", None)
        );
    }

    #[test]
    fn rejects_roots_list_on_2026_07_28_with_method_not_found() {
        let request = ServerRequest::ListRootsRequest(ListRootsRequest::default());
        let error = enforce_on(ProtocolVersion::V_2026_07_28, &request).unwrap_err();
        assert_eq!(
            error,
            ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "roots/list", None)
        );
    }

    #[test]
    fn rejects_elicitation_on_2026_07_28_with_method_not_found() {
        let request = ServerRequest::ElicitRequest(ElicitRequest::new(
            ElicitRequestParams::UrlElicitationParams {
                meta: None,
                message: "open the page".to_owned(),
                url: "https://example.com".to_owned(),
                elicitation_id: String::new(),
            },
        ));
        let error = enforce_on(ProtocolVersion::V_2026_07_28, &request).unwrap_err();
        assert_eq!(
            error,
            ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "elicitation/create", None)
        );
    }

    #[test]
    fn accepts_custom_request_on_2026_07_28() {
        let request = ServerRequest::CustomRequest(CustomRequest::new("x/custom", None));
        assert_eq!(enforce_on(ProtocolVersion::V_2026_07_28, &request), Ok(()));
    }

    #[test]
    fn rejects_malformed_sampling_on_2026_07_28_with_method_not_found() {
        let request: ServerRequest =
            serde_json::from_value(serde_json::json!({ "method": "sampling/createMessage" }))
                .unwrap();
        assert!(matches!(request, ServerRequest::CustomRequest(_)));
        let error = enforce_on(ProtocolVersion::V_2026_07_28, &request).unwrap_err();
        assert_eq!(
            error,
            ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "sampling/createMessage", None)
        );
    }

    #[test]
    fn accepts_sampling_on_2025_11_25() {
        assert_eq!(
            enforce_on(ProtocolVersion::V_2025_11_25, &sampling()),
            Ok(())
        );
    }

    #[test]
    fn accepts_sampling_before_peer_info_is_known() {
        assert_eq!(RoleClient::enforce_peer_request(&sampling(), None), Ok(()));
    }
}

#[cfg(test)]
mod list_page_cap_tests {
    use super::*;
    use crate::model::Cursor;

    struct Page {
        cursor: Option<Cursor>,
    }

    impl PaginatedResult for Page {
        type Item = u8;

        fn ttl_ms(&self) -> Option<u64> {
            None
        }

        fn cache_scope(&self) -> Option<CacheScope> {
            None
        }

        fn into_page(self) -> (Vec<u8>, Option<Cursor>) {
            (vec![1], self.cursor)
        }
    }

    #[tokio::test]
    async fn none_cursor_ends_the_walk() {
        let pages = std::cell::Cell::new(0usize);
        let result = list_all_pages(
            |params| {
                pages.set(pages.get() + 1);
                let first = params.and_then(|params| params.cursor).is_none();
                async move {
                    Ok(Page {
                        cursor: if first {
                            Some("next".to_string())
                        } else {
                            None
                        },
                    })
                }
            },
            10,
        )
        .await
        .expect("a terminating walk must succeed");
        assert_eq!(result.items, vec![1, 1]);
        assert_eq!(pages.get(), 2);
    }

    #[tokio::test]
    async fn endless_cursor_is_capped() {
        let result = list_all_pages(
            |_cursor| async {
                Ok::<_, ServiceError>(Page {
                    cursor: Some("again".to_string()),
                })
            },
            3,
        )
        .await;
        assert!(
            matches!(
                result,
                Err(ServiceError::ListPaginationExceeded { max_pages: 3 })
            ),
            "expected the cap, got {result:?}"
        );
    }

    #[tokio::test]
    async fn empty_string_cursor_is_not_the_end() {
        // The spec explicitly allows "" as a cursor, so it must keep the walk
        // going — the cap is the only thing that stops it.
        let result = list_all_pages(
            |_cursor| async {
                Ok::<_, ServiceError>(Page {
                    cursor: Some(String::new()),
                })
            },
            2,
        )
        .await;
        assert!(
            matches!(
                result,
                Err(ServiceError::ListPaginationExceeded { max_pages: 2 })
            ),
            "empty cursor must not terminate the walk, got {result:?}"
        );
    }

    #[tokio::test]
    async fn final_page_may_arrive_at_the_limit() {
        let pages = std::cell::Cell::new(0usize);
        let result = list_all_pages(
            |_cursor| {
                pages.set(pages.get() + 1);
                let last = pages.get() == 2;
                async move {
                    Ok::<_, ServiceError>(Page {
                        cursor: if last { None } else { Some("p2".to_string()) },
                    })
                }
            },
            2,
        )
        .await
        .expect("finishing exactly on the last allowed page must succeed");
        assert_eq!(result.items.len(), 2);
    }

    #[test]
    fn stale_fallback_predicate_only_allows_availability_failures() {
        assert!(is_stale_fallback_eligible(&ServiceError::TransportClosed));
        assert!(is_stale_fallback_eligible(&ServiceError::Timeout {
            timeout: std::time::Duration::from_secs(1),
        }));
        let generic_transport = ServiceError::TransportSend(DynamicTransportError::from_parts(
            "test-transport",
            std::any::TypeId::of::<()>(),
            Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "connection reset",
            )),
        ));
        assert!(is_stale_fallback_eligible(&generic_transport));
        assert!(!should_invalidate_cache_on_error(&generic_transport));

        let mcp_err = ServiceError::McpError(ErrorData::resource_not_found("missing", None));
        assert!(!is_stale_fallback_eligible(&mcp_err));
        assert!(should_invalidate_cache_on_error(&mcp_err));

        assert!(!is_stale_fallback_eligible(
            &ServiceError::UnexpectedResponse
        ));
        assert!(!should_invalidate_cache_on_error(
            &ServiceError::UnexpectedResponse
        ));

        let cancelled = ServiceError::Cancelled { reason: None };
        assert!(!is_stale_fallback_eligible(&cancelled));
        assert!(!should_invalidate_cache_on_error(&cancelled));

        #[cfg(feature = "transport-streamable-http-client")]
        {
            use crate::transport::streamable_http_client::{
                AuthRequiredError, InsufficientScopeError,
            };

            let err_401 = ServiceError::TransportSend(DynamicTransportError::from_parts(
                "http",
                std::any::TypeId::of::<()>(),
                Box::new(AuthRequiredError::new("Bearer".to_string())),
            ));
            assert!(!is_stale_fallback_eligible(&err_401));
            assert!(should_invalidate_cache_on_error(&err_401));

            let err_403 = ServiceError::TransportSend(DynamicTransportError::from_parts(
                "http",
                std::any::TypeId::of::<()>(),
                Box::new(InsufficientScopeError::new(
                    "Bearer error=\"insufficient_scope\"".to_string(),
                    Some("read".to_string()),
                )),
            ));
            assert!(!is_stale_fallback_eligible(&err_403));
            assert!(should_invalidate_cache_on_error(&err_403));
        }
    }
}
