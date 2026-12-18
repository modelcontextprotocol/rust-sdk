use std::time::Duration;

use mcp_example_echo::{self as echo, Echo};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ServerHandler, ServiceError, ServiceExt,
    extension::Server,
    model::{CustomRequest, ErrorCode, ProtocolVersion, ResultType},
};

struct Handler;
impl ServerHandler for Handler {}

#[tokio::test]
async fn discover_and_call_echo() -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(10), round_trip()).await?
}

async fn round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let mut server = Server::new(Handler);
    server.register(echo::extension()?)?;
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

    let info = client.peer_info().expect("server discovery");
    assert!(
        info.capabilities
            .extensions
            .as_ref()
            .is_some_and(|caps| caps.contains_key(echo::ID))
    );

    let missing_text = CustomRequest::new("example.org/echo/read", None);
    assert!(matches!(
        client.send_request(missing_text.into()).await,
        Err(ServiceError::McpError(err)) if err.code == ErrorCode::INVALID_PARAMS
    ));

    let message = Echo {
        text: "Hello, 世界!".into(),
    };
    let reply = echo::method()?.call(client.peer(), &message).await?;
    assert_eq!(reply.result_type, ResultType::COMPLETE);
    assert_eq!(reply.text, message.text);

    let server = task.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
