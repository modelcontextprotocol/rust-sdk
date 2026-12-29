use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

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
        ServerCapabilities, ServerResult,
    },
    service::NotificationContext,
};

pub mod prompt;
pub mod tool;

#[non_exhaustive]
pub struct Router<S> {
    pub tool_router: tool::ToolRouter<S>,
    pub prompt_router: prompt::PromptRouter<S>,
    pub service: Arc<S>,
    peer_slot: Arc<std::sync::OnceLock<crate::service::Peer<RoleServer>>>,
    /// Tracks whether the wrapped handler has ever returned a paginated
    /// result (`next_cursor: Some`). Used to distinguish handler-issued
    /// cursors from unissued ones on the Ok branch of List*/List*.
    has_paginated: AtomicBool,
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
            has_paginated: AtomicBool::new(false),
        }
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
        let client_capabilities = context.client_capabilities();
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
                if self
                    .tool_router
                    .map
                    .contains_key(request.params.name.as_ref())
                    || !self.tool_router.transparent_when_not_found
                {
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
                    shape_result_for_protocol_version(
                        result,
                        protocol_version.as_ref(),
                        client_capabilities.as_ref(),
                    )
                } else {
                    self.service
                        .handle_request(ClientRequest::CallToolRequest(request), context)
                        .await
                }
            }
            ClientRequest::ListToolsRequest(request) => {
                validate_request_meta(self, &context, false)?;
                if !self.tool_router.transparent_when_not_found {
                    reject_cursor(request.params.as_ref())?;
                    let tools = self.tool_router.list_all();
                    return shape_result_for_protocol_version(
                        Ok(ServerResult::ListToolsResult(ListToolsResult {
                            tools,
                            ..Default::default()
                        })),
                        protocol_version.as_ref(),
                        client_capabilities.as_ref(),
                    );
                }
                let cursor_check = reject_cursor(request.params.as_ref());
                let first_page = cursor_check.is_ok();
                let mut result = match self
                    .service
                    .handle_request(ClientRequest::ListToolsRequest(request), context)
                    .await
                {
                    Ok(ServerResult::ListToolsResult(result)) => {
                        if result.next_cursor.is_some() {
                            self.has_paginated.store(true, Ordering::Relaxed);
                        }
                        // If the wrapped handler has never paginated, reject
                        // any cursor the client sent — it was not issued by
                        // this handler. Otherwise an unissued cursor silently
                        // drops routed items instead of returning -32602.
                        // Once the handler has paginated at least once,
                        // cursors are considered potentially valid (the
                        // handler validates them).
                        if !first_page && !self.has_paginated.load(Ordering::Relaxed) {
                            cursor_check?;
                        }
                        result
                    }
                    Err(error) if error.code == crate::model::ErrorCode::METHOD_NOT_FOUND => {
                        cursor_check?;
                        ListToolsResult::default()
                    }
                    other => return other,
                };
                let mut tools = if first_page {
                    self.tool_router.list_all()
                } else {
                    Vec::new()
                };
                tools.extend(
                    result
                        .tools
                        .into_iter()
                        .filter(|tool| !self.tool_router.map.contains_key(tool.name.as_ref())),
                );
                result.tools = tools;
                shape_result_for_protocol_version(
                    Ok(ServerResult::ListToolsResult(result)),
                    protocol_version.as_ref(),
                    client_capabilities.as_ref(),
                )
            }
            ClientRequest::GetPromptRequest(request) => {
                if self.prompt_router.has_route(request.params.name.as_ref()) {
                    validate_request_meta(self, &context, false)?;
                    let prompt_context =
                        crate::handler::server::prompt::PromptContext::from_request(
                            self.service.as_ref(),
                            request.params,
                            context,
                        );
                    let result = self
                        .prompt_router
                        .get_prompt(prompt_context)
                        .await
                        .map(ServerResult::from);
                    shape_result_for_protocol_version(
                        result,
                        protocol_version.as_ref(),
                        client_capabilities.as_ref(),
                    )
                } else {
                    self.service
                        .handle_request(ClientRequest::GetPromptRequest(request), context)
                        .await
                }
            }
            ClientRequest::ListPromptsRequest(request) => {
                validate_request_meta(self, &context, false)?;
                let cursor_check = reject_cursor(request.params.as_ref());
                let first_page = cursor_check.is_ok();
                let mut result = match self
                    .service
                    .handle_request(ClientRequest::ListPromptsRequest(request), context)
                    .await
                {
                    Ok(ServerResult::ListPromptsResult(result)) => {
                        if result.next_cursor.is_some() {
                            self.has_paginated.store(true, Ordering::Relaxed);
                        }
                        // If the wrapped handler has never paginated, reject
                        // any cursor the client sent — it was not issued by
                        // this handler. Otherwise an unissued cursor silently
                        // drops routed items instead of returning -32602.
                        // Once the handler has paginated at least once,
                        // cursors are considered potentially valid (the
                        // handler validates them).
                        if !first_page && !self.has_paginated.load(Ordering::Relaxed) {
                            cursor_check?;
                        }
                        result
                    }
                    Err(error) if error.code == crate::model::ErrorCode::METHOD_NOT_FOUND => {
                        cursor_check?;
                        ListPromptsResult::default()
                    }
                    other => return other,
                };
                let mut prompts = if first_page {
                    self.prompt_router.list_all()
                } else {
                    Vec::new()
                };
                prompts.extend(
                    result
                        .prompts
                        .into_iter()
                        .filter(|prompt| !self.prompt_router.has_route(prompt.name.as_ref())),
                );
                result.prompts = prompts;
                shape_result_for_protocol_version(
                    Ok(ServerResult::ListPromptsResult(result)),
                    protocol_version.as_ref(),
                    client_capabilities.as_ref(),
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

    #[tokio::test]
    async fn test_router_deferred_notifier_e2e() {
        let mut router = Router::new(DummyHandler).with_tool(tool::ToolRoute::new_dyn(
            Tool::new("my_tool", "test", Arc::new(Default::default())),
            |_ctx| Box::pin(async { Ok(CallToolResult::default().into()) }),
        ));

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

    #[cfg(all(feature = "client", not(feature = "local")))]
    #[tokio::test]
    async fn test_router_lists_wrapped_handler_tools_when_transparent() {
        use crate::{
            ServiceExt,
            model::{
                CallToolRequestParams, CallToolResponse, ContentBlock, ErrorCode, ListToolsResult,
                PaginatedRequestParams, ServerCapabilities, ServerConfig,
            },
            service::RequestContext,
        };
        struct ToolHandler(Vec<Tool>);
        impl ServerHandler for ToolHandler {
            fn get_info(&self) -> ServerConfig {
                ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            }
            async fn list_tools(
                &self,
                _: Option<PaginatedRequestParams>,
                _: RequestContext<RoleServer>,
            ) -> Result<ListToolsResult, crate::ErrorData> {
                Ok(ListToolsResult {
                    tools: self.0.clone(),
                    ..Default::default()
                })
            }
            async fn call_tool(
                &self,
                req: CallToolRequestParams,
                _: RequestContext<RoleServer>,
            ) -> Result<CallToolResponse, crate::ErrorData> {
                let text = format!("from handler: {}", req.name);
                Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
            }
        }
        let mk =
            |n: &str, d: &str| Tool::new(n.to_owned(), d.to_owned(), Arc::new(Default::default()));
        let rt = |n: &str, d: &str| {
            tool::ToolRoute::new_dyn(mk(n, d), |_| {
                Box::pin(async { Ok(CallToolResult::default().into()) })
            })
        };
        let opaque =
            Router::new(ToolHandler(vec![mk("handler-tool", "h")])).with_tool(rt("routed", "r"));
        let (st, ct) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let _ = opaque.serve(st).await.unwrap().waiting().await;
        });
        let oc = ().serve(ct).await.unwrap();
        let onames: Vec<_> = oc
            .list_tools(None)
            .await
            .unwrap()
            .tools
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(onames, vec!["routed"]);

        let mut r = Router::new(ToolHandler(vec![
            mk("shared", "h"),
            mk("handler-tool", "h"),
        ]))
        .with_tool(rt("routed", "r"))
        .with_tool(rt("shared", "r"));
        r.tool_router.transparent_when_not_found = true;
        let (st, ct) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let _ = r.serve(st).await.unwrap().waiting().await;
        });
        let c = ().serve(ct).await.unwrap();
        let listed = c.list_tools(None).await.unwrap();
        let names: Vec<&str> = listed.tools.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names, vec!["routed", "shared", "handler-tool"]);
        assert_eq!(listed.tools[1].description.as_deref(), Some("r"));
        let res = c
            .call_tool(CallToolRequestParams::new("handler-tool"))
            .await
            .unwrap();
        assert!(
            serde_json::to_value(&res)
                .unwrap()
                .to_string()
                .contains("from handler: handler-tool")
        );

        struct DefaultTools;
        impl ServerHandler for DefaultTools {
            fn get_info(&self) -> ServerConfig {
                ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            }
        }
        let mut dr = Router::new(DefaultTools);
        dr.tool_router.transparent_when_not_found = true;
        let (st, ct) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let _ = dr.serve(st).await.unwrap().waiting().await;
        });
        let dc = ().serve(ct).await.unwrap();
        let cur = PaginatedRequestParams::default().with_cursor(Some("unissued".into()));
        let err = dc.list_tools(Some(cur)).await.unwrap_err();
        assert!(
            matches!(err, crate::ServiceError::McpError(e) if e.code == ErrorCode::INVALID_PARAMS)
        );
    }
}
