//! A handler that panics must still produce a response, or the caller waits forever.
#![cfg(not(feature = "local"))]

use std::time::Duration;

use rmcp::{
    ServiceError, ServiceExt,
    model::{CallToolRequestParams, ErrorCode},
    tool, tool_router,
};

#[derive(Clone)]
struct PanickingServer;

#[tool_router(server_handler)]
impl PanickingServer {
    #[tool(description = "Always panics")]
    async fn boom(&self) -> String {
        panic!("secret detail")
    }

    #[tool(description = "Always works")]
    async fn fine(&self) -> String {
        "ok".to_string()
    }
}

#[tokio::test]
async fn panicking_tool_is_answered_with_an_internal_error() -> anyhow::Result<()> {
    let (server_io, client_io) = tokio::io::duplex(4096);
    let server = tokio::spawn(async move {
        PanickingServer.serve(server_io).await?.waiting().await?;
        anyhow::Ok(())
    });
    let client = ().serve(client_io).await?;

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        client.call_tool(CallToolRequestParams::new("boom")),
    )
    .await
    .expect("a panicking tool must still be answered")
    .expect_err("a panicking tool must not succeed");

    let ServiceError::McpError(error) = error else {
        panic!("unexpected error: {error:?}");
    };
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
    assert!(!error.message.contains("secret detail"), "{error:?}");

    // The connection survives and keeps serving other calls.
    client.call_tool(CallToolRequestParams::new("fine")).await?;

    client.cancel().await?;
    server.await??;
    Ok(())
}
