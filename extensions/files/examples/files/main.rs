//! Run with `cargo run --manifest-path extensions/files/Cargo.toml --example files`.
mod handler;

use bytes::Bytes;
use handler::{REPORT, Tools};
use mcp_example_files::{
    Storage, UPLOAD_STOPPED, call_with_file, client_extension, client_transport, receive_file,
};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ServiceError, ServiceExt,
    extension::{Client, Server},
    model::{CallToolRequestParams, ProtocolVersion},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = Storage::bind().await?;
    let mut server = Server::new(Tools);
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
    let size = bytes.len();
    let request = CallToolRequestParams::new("fingerprint");
    let result = match call_with_file(&client, request, "file", "sample.bin", bytes).await {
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
    assert_eq!(output["size"], size);
    println!(
        "fingerprint received {} bytes, SHA-256 {}",
        output["size"], output["sha256"]
    );

    // On the same connection, opt into a download for just this call.
    let request = CallToolRequestParams::new("export_report");
    let (result, file) = receive_file(client.call_tool(request)).await?;
    let file = file.ok_or("Expected a report")?;
    let received = tokio::fs::read_to_string(file.as_path()).await?;
    assert_eq!(received.as_bytes(), REPORT);
    let description = result
        .content
        .first()
        .and_then(|block| block.as_text())
        .ok_or("Missing report description")?;
    println!("{}\n{received}", description.text);

    client.cancel().await?;
    task.await??.cancel().await?;
    Ok(())
}

#[test]
fn both_tools_on_one_connection() -> Result<(), Box<dyn std::error::Error>> {
    main()
}
