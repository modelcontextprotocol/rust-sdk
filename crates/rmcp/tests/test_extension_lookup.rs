#![cfg(all(
    feature = "client",
    feature = "server",
    not(feature = "local"),
    feature = "transport-async-rw"
))]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData, RoleServer, ServerHandler, ServiceError,
    ServiceExt,
    extension::{Middleware, MiddlewareFuture, Next, ReceiveContext, Server},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientRequest, JsonObject,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, RequestMetaObject,
        ServerCapabilities, ServerConfig, ServerResult, Tool,
    },
    service::RequestContext,
};

const VIEW: &str = "example.org/view";

#[derive(Default)]
struct Catalog {
    calls: AtomicUsize,
}

impl ServerHandler for Catalog {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        panic!("a direct lookup must not enumerate tools")
    }

    async fn get_tool_for_request<'a>(
        &'a self,
        name: &'a str,
        ctx: &'a RequestContext<RoleServer>,
    ) -> Result<Option<Tool>, ErrorData> {
        assert_eq!(name, "read");
        match ctx.meta.get(VIEW).and_then(|v| v.as_str()) {
            Some("visible") => Ok(Some(Tool::new("read", "Read", JsonObject::new()))),
            Some("hidden") => Ok(None),
            _ => Err(ErrorData::invalid_request("unavailable view", None)),
        }
    }

    async fn call_tool(
        &self,
        _: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.calls.fetch_add(1, SeqCst);
        Ok(CallToolResult::success(vec![]).into())
    }
}

struct RequireVisibleTool;

impl Middleware<RoleServer> for RequireVisibleTool {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        ctx: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        Box::pin(async move {
            if let ClientRequest::CallToolRequest(call) = &request
                && ctx.get_tool(&call.params.name).await?.is_none()
            {
                return Err(ErrorData::invalid_params("unknown tool", None));
            }
            next.run(request).await
        })
    }
}

#[tokio::test]
async fn boxed_service_looks_up_the_same_tool_for_each_request() -> anyhow::Result<()> {
    let catalog = Arc::new(Catalog::default());
    let mut server = Server::new(catalog.clone().into_dyn());
    server.layer(RequireVisibleTool);
    let (a, b) = tokio::io::duplex(8192);
    let server = tokio::spawn(server.build()?.serve(a));
    let client = ()
        .serve_with_lifecycle(
            b,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    let request = |view: &'static str| {
        let mut params = CallToolRequestParams::new("read");
        let mut meta = RequestMetaObject::new();
        meta.insert(VIEW.into(), view.into());
        params.meta = Some(meta);
        params
    };
    client.call_tool(request("visible")).await?;
    for (view, expected) in [("hidden", "unknown tool"), ("missing", "unavailable view")] {
        assert!(matches!(
            client.call_tool(request(view)).await,
            Err(ServiceError::McpError(error)) if error.message == expected
        ));
    }
    assert_eq!(catalog.calls.load(SeqCst), 1);
    let server = server.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
