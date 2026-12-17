use std::time::Duration;

use mcp_example_audit::Counts;
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ServerHandler, ServiceError, ServiceExt,
    extension::Server,
    model::{CustomRequest, ErrorCode, ProtocolVersion, ServerCapabilities, ServerConfig},
};

struct Handler;
impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[tokio::test]
async fn count_and_forward_requests() -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(10), round_trip()).await?
}

async fn round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let counts = Counts::default();
    let mut server = Server::new(Handler);
    server.register(counts.extension())?;
    let (server_io, client_io) = tokio::io::duplex(4096);
    let task = tokio::spawn(server.build()?.serve(server_io));
    let client = ()
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    assert!(client.list_tools(None).await?.tools.is_empty());
    for name in ["example.org/unknown/one", "example.org/unknown/two"] {
        let request = CustomRequest::new(name, None);
        assert!(matches!(
            client.send_request(request.into()).await,
            Err(ServiceError::McpError(err)) if err.code == ErrorCode::METHOD_NOT_FOUND
        ));
    }

    let seen = counts.snapshot();
    assert_eq!(seen.get("server/discover"), Some(&1));
    assert_eq!(seen.get("tools/list"), Some(&1));
    assert_eq!(seen.get("custom"), Some(&2));
    assert_eq!(seen.len(), 3);

    let server = task.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
