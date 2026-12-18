//! Application code. rmcp supplies the parameters just like any other tool.
use std::path::Path;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use mcp_example_files::{DownloadableFile, UploadedFile, download_only};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool,
    tool_router,
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

pub struct Tools;

pub const REPORT: &[u8] = b"item,count\napple,3\npear,6\n";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Fingerprint {
    file: UploadedFile,
}

#[tool_router(server_handler)]
impl Tools {
    /// Return the size and SHA-256 of the selected file.
    #[tool]
    async fn fingerprint(
        &self,
        Parameters(input): Parameters<Fingerprint>,
    ) -> Result<CallToolResult, ErrorData> {
        fingerprint_file(input.file.as_path()).await
    }

    /// Download the latest report.
    #[tool(meta = download_only())]
    async fn export_report(&self) -> Result<DownloadableFile, ErrorData> {
        DownloadableFile::new("report.csv", "text/csv", Bytes::from_static(REPORT))
    }
}

async fn fingerprint_file(path: &Path) -> Result<CallToolResult, ErrorData> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| ErrorData::internal_error("Could not read the uploaded file", None))?;
    Ok(CallToolResult::structured(json!({
        "size": bytes.len(),
        "sha256": URL_SAFE_NO_PAD.encode(Sha256::digest(&bytes))
    })))
}
