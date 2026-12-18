//! Run with `cargo run --manifest-path extensions/upload/Cargo.toml`.
use bytes::Bytes;
use mcp_example_upload::{
    FingerprintTool, Storage, UPLOAD_STOPPED, client_extension, client_transport, fingerprint,
};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ServiceError, ServiceExt,
    extension::{Client, Server},
    model::ProtocolVersion,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = Storage::bind().await?;
    let mut server = Server::new(FingerprintTool);
    server.register(store.extension())?;
    let mut client = Client::new(());
    client.register(client_extension(store.address))?;

    let (a, b) = tokio::io::duplex(8192);
    let task = tokio::spawn(server.build()?.serve(a));
    let client = client
        .build()?
        .serve_with_lifecycle(
            client_transport(b),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    // The host selects these bytes. No model-controlled file path or URL.
    let bytes = Bytes::from(vec![42; 2 * 1024 * 1024]);
    let result = match fingerprint(&client, "sample.bin", bytes).await {
        Ok(result) if result.is_error != Some(true) => result,
        Ok(_) => return Err("The server rejected the file.".into()),
        Err(ServiceError::Cancelled {
            reason: Some(reason),
        }) if reason == UPLOAD_STOPPED => {
            return Err(UPLOAD_STOPPED.into());
        }
        Err(_) => return Err("Outcome unknown. Get fresh approval before trying again.".into()),
    };
    let output = result.structured_content.ok_or("Missing fingerprint")?;
    println!("{} bytes, SHA-256 {}", output["size"], output["sha256"]);

    let server = task.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
