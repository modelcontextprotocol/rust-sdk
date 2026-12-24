use std::{borrow::Cow, sync::Arc};

use prompt::{IntoPromptRoute, PromptRoute};
use tool::{IntoToolRoute, ToolRoute};

use super::{
    ServerHandler, common::reject_cursor, reject_undeclared_task,
    shape_result_for_protocol_version, validate_request_meta,
};
use crate::{
    RoleServer, Service,
    model::{
        ClientNotification, ClientRequest, ListPromptsResult, ListToolsResult, ProtocolVersion,
        ServerCapabilities, ServerResult, Tool,
    },
    service::{MaybeBoxFuture, NotificationContext, RequestContext},
};

pub mod prompt;
pub mod tool;

#[non_exhaustive]
pub struct Router<S> {
    pub tool_router: tool::ToolRouter<S>,
    pub prompt_router: prompt::PromptRouter<S>,
    pub service: Arc<S>,
    peer_slot: Arc<std::sync::OnceLock<crate::service::Peer<RoleServer>>>,
}

impl<S> Router<S>
where
    S: ServerHandler,
{
    pub fn new(service: S) -> Self {
        let (notifier, peer_slot) = tool::ToolRouter::<S>::deferred_peer_notifier();
        let mut tool_router = tool::ToolRouter::new();
        tool_router.set_notifier(notifier);
        Self {
            tool_router,
            prompt_router: prompt::PromptRouter::new(),
            service: Arc::new(service),
            peer_slot,
        }
    }

    // A disabled route still shadows a same-named tool on the inner service.
    fn handles_tool(&self, name: &str) -> bool {
        !self.tool_router.transparent_when_not_found || self.tool_router.map.contains_key(name)
    }

    pub fn with_tool<R, A>(mut self, route: R) -> Self
    where
        R: IntoToolRoute<S, A>,
    {
        self.tool_router.add_route(route.into_tool_route());
        self
    }

    pub fn with_tools(mut self, routes: impl IntoIterator<Item = ToolRoute<S>>) -> Self {
        for route in routes {
            self.tool_router.add_route(route);
        }
        self
    }

    pub fn with_prompt<R, A: 'static>(mut self, route: R) -> Self
    where
        R: IntoPromptRoute<S, A>,
    {
        self.prompt_router.add_route(route.into_prompt_route());
        self
    }

    pub fn with_prompts(mut self, routes: impl IntoIterator<Item = PromptRoute<S>>) -> Self {
        for route in routes {
            self.prompt_router.add_route(route);
        }
        self
    }

    /// Adds the capabilities the router serves to `initialize` and `get_info`.
    ///
    /// `tools.listChanged` is forced on because the notifier installed by
    /// `Router::new` announces every tool route that is enabled or disabled.
    fn add_router_capabilities(&self, capabilities: &mut ServerCapabilities) {
        self.add_router_discover_capabilities(capabilities);
        capabilities
            .tools
            .get_or_insert_with(Default::default)
            .list_changed = Some(true);
    }

    /// Adds the capabilities the router serves to `server/discover`, keeping
    /// the wrapped handler's `listChanged` values.
    ///
    /// `tools` is declared even with no routes, matching what `get_info` has
    /// always reported. `prompts` is declared only when a route exists, so a
    /// handler without prompts does not start advertising them.
    fn add_router_discover_capabilities(&self, capabilities: &mut ServerCapabilities) {
        capabilities.tools.get_or_insert_with(Default::default);
        if !self.prompt_router.map.is_empty() {
            capabilities.prompts.get_or_insert_with(Default::default);
        }
    }
}

impl<S> Service<RoleServer> for Router<S>
where
    S: ServerHandler,
{
    fn lookup_tool<'a>(
        &'a self,
        name: &'a str,
        ctx: &'a RequestContext<RoleServer>,
    ) -> MaybeBoxFuture<'a, Result<Option<Tool>, crate::ErrorData>> {
        if !self.handles_tool(name) {
            return Box::pin(self.service.get_tool_for_request(name, ctx));
        }
        Box::pin(std::future::ready(Ok(self.tool_router.get(name).cloned())))
    }

    async fn handle_notification(
        &self,
        notification: <RoleServer as crate::service::ServiceRole>::PeerNot,
        context: NotificationContext<RoleServer>,
    ) -> Result<(), crate::ErrorData> {
        if matches!(
            &notification,
            ClientNotification::InitializedNotification(_)
        ) {
            let _ = self.peer_slot.set(context.peer.clone());
        }
        self.service
            .handle_notification(notification, context)
            .await
    }
    async fn handle_request(
        &self,
        request: <RoleServer as crate::service::ServiceRole>::PeerReq,
        context: crate::service::RequestContext<RoleServer>,
    ) -> Result<<RoleServer as crate::service::ServiceRole>::Resp, crate::ErrorData> {
        let protocol_version = context.protocol_version();
        match request {
            ClientRequest::InitializeRequest(request) => self
                .service
                .handle_request(ClientRequest::InitializeRequest(request), context)
                .await
                .map(|mut result| {
                    if let ServerResult::InitializeResult(result) = &mut result {
                        self.add_router_capabilities(&mut result.capabilities);
                    }
                    result
                }),
            ClientRequest::DiscoverRequest(request) => self
                .service
                .handle_request(ClientRequest::DiscoverRequest(request), context)
                .await
                .map(|mut result| {
                    if let ServerResult::DiscoverResult(result) = &mut result {
                        self.add_router_discover_capabilities(&mut result.capabilities);
                    }
                    result
                }),
            ClientRequest::CallToolRequest(request) => {
                if self.handles_tool(&request.params.name) {
                    validate_request_meta(self, &context, false)?;
                    let client_declared_tasks = context
                        .client_capabilities()
                        .is_some_and(|caps| caps.supports_tasks());
                    let tool_call_context = crate::handler::server::tool::ToolCallContext::new(
                        self.service.as_ref(),
                        request.params,
                        context,
                    );
                    let result =
                        self.tool_router
                            .call(tool_call_context)
                            .await
                            .and_then(|response| {
                                reject_undeclared_task(&response, client_declared_tasks)?;
                                Ok(ServerResult::from(response))
                            });
                    shape_result_for_protocol_version(result, protocol_version.as_ref())
                } else {
                    self.service
                        .handle_request(ClientRequest::CallToolRequest(request), context)
                        .await
                }
            }
            ClientRequest::ListToolsRequest(request) => {
                validate_request_meta(self, &context, false)?;
                reject_cursor(request.params.as_ref())?;
                let tools = self.tool_router.list_all();
                shape_result_for_protocol_version(
                    Ok(ServerResult::ListToolsResult(ListToolsResult {
                        tools,
                        ..Default::default()
                    })),
                    protocol_version.as_ref(),
                )
            }
            ClientRequest::GetPromptRequest(request) => {
                if self.prompt_router.has_route(request.params.name.as_ref()) {
                    validate_request_meta(self, &context, false)?;
                    let prompt_context = crate::handler::server::prompt::PromptContext::new(
                        self.service.as_ref(),
                        request.params.name,
                        request.params.arguments,
                        context,
                    );
                    let result = self
                        .prompt_router
                        .get_prompt(prompt_context)
                        .await
                        .map(ServerResult::from);
                    shape_result_for_protocol_version(result, protocol_version.as_ref())
                } else {
                    self.service
                        .handle_request(ClientRequest::GetPromptRequest(request), context)
                        .await
                }
            }
            ClientRequest::ListPromptsRequest(request) => {
                validate_request_meta(self, &context, false)?;
                reject_cursor(request.params.as_ref())?;
                let prompts = self.prompt_router.list_all();
                shape_result_for_protocol_version(
                    Ok(ServerResult::ListPromptsResult(ListPromptsResult {
                        prompts,
                        ..Default::default()
                    })),
                    protocol_version.as_ref(),
                )
            }
            rest => self.service.handle_request(rest, context).await,
        }
    }

    fn get_info(&self) -> <RoleServer as crate::service::ServiceRole>::Info {
        let mut info = ServerHandler::get_info(&self.service);
        self.add_router_capabilities(&mut info.capabilities);
        info
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        ServerHandler::supported_protocol_versions(&self.service)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        model::{CallToolResult, ClientNotification, ServerNotification, Tool},
        service::{AtomicU32RequestIdProvider, Peer, PeerSinkMessage, RequestIdProvider},
    };

    struct DummyHandler;
    impl ServerHandler for DummyHandler {}

    async fn recv_notification(
        rx: &mut tokio::sync::mpsc::Receiver<PeerSinkMessage<RoleServer>>,
    ) -> ServerNotification {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");
        match msg {
            PeerSinkMessage::Notification {
                notification,
                responder,
                ..
            } => {
                let _ = responder.send(Ok(()));
                notification
            }
            other => panic!("expected notification, got {other:?}"),
        }
    }

    fn test_tool() -> tool::ToolRoute<DummyHandler> {
        tool::ToolRoute::new_dyn(
            Tool::new("my_tool", "test", Arc::new(Default::default())),
            |_ctx| Box::pin(async { Ok(CallToolResult::default().into()) }),
        )
    }

    #[tokio::test]
    async fn bound_notifier_from_outside_local_set_runs_middleware_once() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tokio::io::{AsyncBufReadExt, BufReader};

        use crate::{
            ServiceError,
            extension::{Middleware, MiddlewareFuture, Next, Server},
            service::serve_directly,
        };

        struct Count(Arc<AtomicUsize>);
        impl Middleware<RoleServer> for Count {
            fn notify<'a>(
                &'a self,
                notification: ServerNotification,
                _: &'a Peer<RoleServer>,
                next: Next<'a, ServerNotification, (), ServiceError>,
            ) -> MiddlewareFuture<'a, Result<(), ServiceError>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                next.run(notification)
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let mut server = Server::new(DummyHandler);
        server.layer(Count(calls.clone()));
        let server = server.build()?;
        let (io, remote) = tokio::io::duplex(4096);
        let local = tokio::task::LocalSet::new();
        let running = local
            .run_until(async { serve_directly::<RoleServer, _, _, _, _>(server, io, None) })
            .await;

        // A synchronous router update need not run inside the service's LocalSet.
        let mut tools = tool::ToolRouter::new().with_route(test_tool());
        tools.bind_peer_notifier(running.peer());
        tools.disable_route("my_tool");

        let mut line = String::new();
        let mut reader = BufReader::new(remote);
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            reader.read_line(&mut line),
        );
        local.run_until(read).await??;
        let message: serde_json::Value = serde_json::from_str(&line)?;
        assert_eq!(message["method"], "notifications/tools/list_changed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        local.run_until(running.cancel()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_router_deferred_notifier_e2e() {
        let mut router = Router::new(DummyHandler).with_tool(test_tool());

        let id_provider: Arc<dyn RequestIdProvider> =
            Arc::new(AtomicU32RequestIdProvider::default());
        let (peer, mut rx) = Peer::<RoleServer>::new(id_provider, None);

        let context = crate::service::NotificationContext {
            peer: peer.clone(),
            meta: Default::default(),
            extensions: Default::default(),
        };
        router
            .handle_notification(
                ClientNotification::InitializedNotification(Default::default()),
                context,
            )
            .await
            .unwrap();

        router.tool_router.disable_route("my_tool");
        assert!(matches!(
            recv_notification(&mut rx).await,
            ServerNotification::ToolListChangedNotification(_)
        ));

        router.tool_router.enable_route("my_tool");
        assert!(matches!(
            recv_notification(&mut rx).await,
            ServerNotification::ToolListChangedNotification(_)
        ));
    }
}
