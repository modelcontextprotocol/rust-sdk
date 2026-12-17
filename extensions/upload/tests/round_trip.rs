use std::time::Duration;

use mcp_example_upload::{self as upload, Upload};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ServerHandler, ServiceError, ServiceExt,
    extension::Server,
    model::{ErrorCode, ProtocolVersion, ResultType},
};

struct Handler;
impl ServerHandler for Handler {}

fn file(name: &str, size: usize) -> Upload {
    Upload {
        name: name.into(),
        bytes: vec![7; size],
    }
}

#[tokio::test]
async fn validate_and_replace_uploads() -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(60), round_trip()).await?
}

async fn round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let mut server = Server::new(Handler);
    server.register(upload::extension()?)?;
    let (server_io, client_io) = tokio::io::duplex(32 * 1024);
    let task = tokio::spawn(server.build()?.serve(server_io));
    let client = ()
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;
    let put = upload::method()?;

    const MIB: usize = 1024 * 1024;
    for invalid in [
        file("", 1),
        file(&"x".repeat(129), 1),
        file("large", MIB + 1),
    ] {
        assert!(matches!(
            put.call(client.peer(), &invalid).await,
            Err(ServiceError::McpError(err)) if err.code == ErrorCode::INVALID_PARAMS
        ));
    }

    // Rejected inputs must not consume any of the sixteen slots.
    let name = "x".repeat(128);
    let receipt = put.call(client.peer(), &file(&name, MIB)).await?;
    assert_eq!(receipt.result_type, ResultType::COMPLETE);
    assert_eq!(receipt.size, MIB);
    for i in 1..16 {
        put.call(client.peer(), &file(&i.to_string(), 1)).await?;
    }

    assert!(matches!(
        put.call(client.peer(), &file("seventeenth", 1)).await,
        Err(ServiceError::McpError(err)) if err.code == ErrorCode::INVALID_PARAMS
    ));
    let replacement = put.call(client.peer(), &file(&name, 3)).await?;
    assert_eq!(replacement.size, 3);

    let server = task.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
