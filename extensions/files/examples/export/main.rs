//! Run with `cargo run --manifest-path extensions/files/Cargo.toml --example export`.
#[path = "../common/mod.rs"]
mod common;

use std::path::PathBuf;

use mcp_example_files::{DownloadableFile, download_only, receive_file};
use rmcp::{ErrorData, model::CallToolRequestParams, tool, tool_router};

struct Reports {
    report: PathBuf,
}

#[tool_router(server_handler)]
impl Reports {
    /// Download the latest report.
    #[tool(meta = download_only())]
    async fn export_report(&self) -> Result<DownloadableFile, ErrorData> {
        DownloadableFile::from_path(&self.report).await
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The application chooses the file. The caller cannot supply a path.
    let dir = tempfile::tempdir()?;
    let report = dir.path().join("report.csv");
    let csv = "item,count\napple,3\npear,6\n";
    tokio::fs::write(&report, csv).await?;
    let (_store, client, shutdown) = common::connect(Reports { report }).await?;

    // The host opts into receiving the file for this call only.
    let request = CallToolRequestParams::new("export_report");
    let (result, file) = receive_file(client.call_tool(request)).await?;
    let file = file.ok_or("Expected a report")?;
    let received = tokio::fs::read_to_string(file.as_path()).await?;
    assert_eq!(received, csv);
    println!("{}\n{received}", serde_json::to_string(&result.content)?);

    client.cancel().await?;
    shutdown.await?;
    Ok(())
}
