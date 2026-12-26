//! Send and receive adapters over the SDK's typed payloads.
use std::{borrow::Cow, sync::OnceLock};

use super::{
    role::{Message, Reply, Validator},
    *,
};
use crate::{
    Peer, ServiceError,
    model::{GetExtensions, GetMeta, NotificationMetaObject, ProtocolVersion},
};

/// One-use continuation. The SDK retains the envelope and correlation state.
pub struct Next<'a, M, T, E> {
    #[cfg(not(feature = "local"))]
    invoke: Box<dyn FnOnce(M) -> MiddlewareFuture<'a, Result<T, E>> + Send + 'a>,
    #[cfg(feature = "local")]
    invoke: Box<dyn FnOnce(M) -> MiddlewareFuture<'a, Result<T, E>> + 'a>,
}

impl<'a, M, T, E> Next<'a, M, T, E> {
    pub(crate) fn new<F, Fut>(terminal: F) -> Self
    where
        F: FnOnce(M) -> Fut + MaybeSendFuture + 'a,
        Fut: Future<Output = Result<T, E>> + MaybeSendFuture + 'a,
    {
        Self {
            invoke: Box::new(move |message| Box::pin(terminal(message))),
        }
    }

    /// Forward exactly once. Returning without calling this skips inner layers.
    pub fn run(self, message: M) -> MiddlewareFuture<'a, Result<T, E>> {
        (self.invoke)(message)
    }
}

/// Read-only view of the original request context during middleware dispatch.
/// The borrowed service stays local to this round and never travels with the request.
#[derive(Clone, Copy)]
pub struct ReceiveContext<'a, R: Role> {
    request: &'a RequestContext<R>,
    #[cfg(feature = "server")]
    service: &'a dyn crate::service::DynService<R>,
}

impl<R: Role> std::ops::Deref for ReceiveContext<'_, R> {
    type Target = RequestContext<R>;

    fn deref(&self) -> &Self::Target {
        self.request
    }
}

#[cfg(feature = "server")]
impl ReceiveContext<'_, crate::RoleServer> {
    /// Ask the local server for the current tool definition. This never
    /// sends a request, invokes middleware or consumes the continuation.
    /// `None` also covers services that do not implement lookup.
    pub async fn get_tool(&self, name: &str) -> Result<Option<crate::model::Tool>, ErrorData> {
        self.service.lookup_tool(name, self.request).await
    }
}

/// Wrap typed payloads after parsing and before final dispatch or sending.
/// On receive, use `GetMeta` on the message for edits. The context is read-only
/// and retains the initial metadata and non-serialized authorization state.
pub trait Middleware<R: Role>: Send + Sync + 'static {
    /// Edit client request metadata during each initial `server/discover`
    /// or `initialize` attempt. The peer cannot send requests yet. The SDK
    /// supplies the protocol version and advertised capabilities afterwards.
    #[cfg(feature = "client")]
    fn prepare_startup(&self, _method: &str, _meta: &mut crate::model::RequestMetaObject) {}

    fn receive<'a>(
        &'a self,
        request: R::PeerReq,
        _ctx: ReceiveContext<'a, R>,
        next: Next<'a, R::PeerReq, R::Resp, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<R::Resp, ErrorData>> {
        next.run(request)
    }
    fn receive_notification<'a>(
        &'a self,
        notification: R::PeerNot,
        _ctx: &'a NotificationContext<R>,
        next: Next<'a, R::PeerNot, (), ErrorData>,
    ) -> MiddlewareFuture<'a, Result<(), ErrorData>> {
        next.run(notification)
    }
    fn send<'a>(
        &'a self,
        request: R::Req,
        _peer: &'a Peer<R>,
        next: Next<'a, R::Req, R::PeerResp, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<R::PeerResp, ServiceError>> {
        next.run(request)
    }
    fn notify<'a>(
        &'a self,
        notification: R::Not,
        _peer: &'a Peer<R>,
        next: Next<'a, R::Not, (), ServiceError>,
    ) -> MiddlewareFuture<'a, Result<(), ServiceError>> {
        next.run(notification)
    }
}

// Check every boundary, including the terminal. A custom message must not
// disguise itself as a typed request using the same method string.
fn checked<'a, M: Message + Send + Sync + 'a, T: 'a, E: 'a>(
    original: &M,
    next: Next<'a, M, T, E>,
    error: fn(ErrorData) -> E,
) -> Next<'a, M, T, E> {
    let method = original.name().to_owned();
    let kind = std::mem::discriminant(original);
    Next {
        invoke: Box::new(move |message| {
            if message.name() != method || std::mem::discriminant(&message) != kind {
                Box::pin(async move {
                    Err(error(ErrorData::invalid_request(
                        "middleware changed method",
                        None,
                    )))
                })
            } else {
                next.run(message)
            }
        }),
    }
}

// Validate every layer's result, including early returns. Retain the
// original contract outside the payload so a layer cannot replace it.
fn guarded<'a, M: 'a, T: Reply + 'a, E: 'a>(
    method: &str,
    validator: Option<Validator>,
    original_input: Option<&'a OnceLock<Value>>,
    next: Next<'a, M, T, E>,
    error: fn() -> E,
) -> Next<'a, M, T, E> {
    let method = method.to_owned();
    Next {
        invoke: Box::new(move |message| {
            let future = next.run(message);
            Box::pin(async move {
                let reply = future.await?;
                if !reply.allowed(&method, validator.map(|v| v.0))
                    && !original_input
                        .and_then(OnceLock::get)
                        .is_some_and(|original| reply.opaque_input() == Some(original))
                {
                    return Err(error());
                }
                Ok(reply)
            })
        }),
    }
}

// Keep Peer generic over ServiceRole. Only registered services need the
// extension-specific message and response contracts on Role.
pub(crate) trait Outbound<R: ServiceRole>: Send + Sync {
    #[cfg(feature = "client")]
    fn prepare_startup(&self, method: &str, meta: &mut crate::model::RequestMetaObject);

    fn request<'a>(
        &'a self,
        peer: &'a Peer<R>,
        request: R::Req,
        terminal: Next<'a, R::Req, R::PeerResp, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<R::PeerResp, ServiceError>>;

    fn notification<'a>(
        &'a self,
        peer: &'a Peer<R>,
        message: R::Not,
        terminal: Next<'a, R::Not, (), ServiceError>,
    ) -> MiddlewareFuture<'a, Result<(), ServiceError>>;

    #[cfg(feature = "client")]
    fn subscription_item<'a>(
        &'a self,
        peer: &'a Peer<R>,
        message: R::PeerNot,
    ) -> MiddlewareFuture<'a, Result<Option<R::PeerNot>, ServiceError>>;
}

impl<R: Role> Outbound<R> for Stack<R> {
    #[cfg(feature = "client")]
    fn prepare_startup(&self, method: &str, meta: &mut crate::model::RequestMetaObject) {
        for layer in &self.0.layers {
            layer.prepare_startup(method, meta);
        }
    }

    fn request<'a>(
        &'a self,
        peer: &'a Peer<R>,
        request: R::Req,
        terminal: Next<'a, R::Req, R::PeerResp, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<R::PeerResp, ServiceError>> {
        Box::pin(self.send_with(peer, request, move |req| terminal.run(req)))
    }

    fn notification<'a>(
        &'a self,
        peer: &'a Peer<R>,
        message: R::Not,
        mut next: Next<'a, R::Not, (), ServiceError>,
    ) -> MiddlewareFuture<'a, Result<(), ServiceError>> {
        for layer in self.0.layers.iter().rev() {
            let inner = checked(&message, next, ServiceError::McpError);
            next = Next {
                invoke: Box::new(move |msg| layer.notify(msg, peer, inner)),
            };
        }
        next.run(message)
    }

    #[cfg(feature = "client")]
    fn subscription_item<'a>(
        &'a self,
        peer: &'a Peer<R>,
        message: R::PeerNot,
    ) -> MiddlewareFuture<'a, Result<Option<R::PeerNot>, ServiceError>> {
        Box::pin(async move {
            let context = NotificationContext {
                peer: peer.clone(),
                extensions: message.extensions().clone(),
                meta: message.get_meta().clone(),
            };
            let mut item = None;
            let next = Next::new(|notification| {
                item = Some(notification);
                std::future::ready(Ok(()))
            });
            self.receive_notification(message, &context, next)
                .await
                .map_err(ServiceError::McpError)?;
            Ok(item)
        })
    }
}

/// A service configured before negotiation. Serving installs the same stack
/// on its peer for normal outgoing requests and notifications.
pub struct Wrapped<R: Role, S> {
    pub(super) service: S,
    pub(super) stack: Stack<R>,
    pub(super) info: R::Info,
}
impl<R: Role, S> Wrapped<R, S> {
    /// Access the immutable stack for a custom send loop.
    pub fn stack(&self) -> &Stack<R> {
        &self.stack
    }
}

impl<R: Role> Stack<R> {
    /// Wrap a host-supplied sender for one request round.
    ///
    /// The terminal can borrow cancellation state and use the peer's existing
    /// request options. It runs at most once and only after all layers forward.
    /// For multi-round exchanges, await the whole stack before deciding whether
    /// to send a continuation. An error or dropped future must stop the loop.
    pub async fn send_with<F, Fut>(
        &self,
        peer: &Peer<R>,
        mut request: R::Req,
        terminal: F,
    ) -> Result<R::PeerResp, ServiceError>
    where
        F: FnOnce(R::Req) -> Fut + MaybeSendFuture,
        Fut: Future<Output = Result<R::PeerResp, ServiceError>> + MaybeSendFuture,
    {
        if self.0.layers.is_empty() {
            return terminal(request).await;
        }
        R::normalize_outbound(&mut request);
        // A caller may already support an unmodeled input request. Only let
        // the exact response from that terminal pass back up the stack. A
        // layer cannot fabricate this escape path or mutate its payload.
        let original = OnceLock::new();
        let original_input = matches!(
            request.name(),
            "tools/call" | "prompts/get" | "resources/read"
        )
        .then_some(&original);
        let mut next = Next {
            invoke: Box::new(move |req| {
                let sent = terminal(req);
                Box::pin(async move {
                    let reply = sent.await?;
                    if let Some(slot) = original_input
                        && let Some(input) = reply.opaque_input()
                    {
                        let _ = slot.set(input.clone());
                    }
                    Ok(reply)
                })
            }),
        };
        let validator = request.extensions().get::<Validator>().copied();
        for layer in self.0.layers.iter().rev() {
            let inner = checked(&request, next, ServiceError::McpError);
            let outer = Next {
                invoke: Box::new(move |req| layer.send(req, peer, inner)),
            };
            next = guarded(request.name(), validator, original_input, outer, || {
                ServiceError::UnexpectedResponse
            });
        }
        next.run(request).await
    }

    async fn receive_notification<'a>(
        &'a self,
        mut message: R::PeerNot,
        ctx: &'a NotificationContext<R>,
        mut next: Next<'a, R::PeerNot, (), ErrorData>,
    ) -> Result<(), ErrorData> {
        *message.get_meta_mut() = ctx.meta.clone();
        for layer in self.0.layers.iter().rev() {
            let inner = checked(&message, next, std::convert::identity);
            next = Next {
                invoke: Box::new(move |msg| layer.receive_notification(msg, ctx, inner)),
            };
        }
        next.run(message).await
    }
}

impl<R: Role, S: Service<R>> Service<R> for Wrapped<R, S> {
    fn peer_middleware(&self) -> Option<PeerMiddleware<R>> {
        let outbound = if self.stack.0.layers.is_empty() {
            None
        } else {
            Some(Arc::new(self.stack.clone()) as Arc<dyn Outbound<R>>)
        };
        Some(PeerMiddleware(outbound))
    }

    fn get_info(&self) -> R::Info {
        self.info.clone()
    }
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        self.service.supported_protocol_versions()
    }

    async fn handle_request(
        &self,
        mut request: R::PeerReq,
        ctx: RequestContext<R>,
    ) -> Result<R::Resp, ErrorData> {
        R::validate(&self.service, &request, &ctx)?;
        *request.get_meta_mut() = ctx.meta.clone();
        let registry = &self.stack.0;
        let mut next = Next {
            invoke: Box::new(|mut req: R::PeerReq| {
                let mut context = ctx.clone();
                context.meta = std::mem::take(req.get_meta_mut());
                Box::pin(async move {
                    if req.custom()
                        && let Some((_, handler)) = registry.requests.get(req.name())
                    {
                        R::validate(&self.service, &req, &context)?;
                        return handler(req.into_params(), context).await.map(Into::into);
                    }
                    let mut result = self.service.handle_request(req, context).await?;
                    R::advertise(&mut result, &registry.entries);
                    Ok(result)
                })
            }),
        };
        let context = ReceiveContext {
            request: &ctx,
            #[cfg(feature = "server")]
            service: &self.service,
        };
        for layer in registry.layers.iter().rev() {
            let inner = checked(&request, next, std::convert::identity);
            let outer = Next {
                invoke: Box::new(move |req| layer.receive(req, context, inner)),
            };
            let validator = registry
                .requests
                .get(request.name())
                .map(|(validator, _)| *validator);
            next = guarded(request.name(), validator, None, outer, || {
                ErrorData::internal_error("middleware changed result contract", None)
            });
        }
        // The handler shaped its own result, but a layer can replace it.
        R::shape(next.run(request).await, &ctx)
    }

    async fn handle_notification(
        &self,
        notification: R::PeerNot,
        mut ctx: NotificationContext<R>,
    ) -> Result<(), ErrorData> {
        // The service loop moves the original notification metadata with
        // its extensions. Normalize it here, only for configured services.
        if let Some(mut meta) = ctx.extensions.remove::<NotificationMetaObject>() {
            meta.extend(ctx.meta);
            ctx.meta = meta;
        }
        let next = Next {
            invoke: Box::new(|mut msg: R::PeerNot| {
                let mut context = ctx.clone();
                context.meta = std::mem::take(msg.get_meta_mut());
                Box::pin(async move {
                    if msg.custom()
                        && let Some(handler) = self.stack.0.notifications.get(msg.name())
                    {
                        return handler(msg.into_params(), context).await;
                    }
                    self.service.handle_notification(msg, context).await
                })
            }),
        };
        self.stack
            .receive_notification(notification, &ctx, next)
            .await
    }
}
