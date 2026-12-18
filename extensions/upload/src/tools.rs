//! Application code. rmcp supplies the parameters just like any other tool.
use std::path::Path;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use mcp_example_upload::UploadedFile;
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool,
    tool_router,
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

pub struct Tools;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Fingerprint {
    file: UploadedFile,
}

#[tool_router(server_handler, vis = "pub")]
impl Tools {
    /// Return the size and SHA-256 of the selected file.
    #[tool]
    async fn fingerprint(
        &self,
        Parameters(input): Parameters<Fingerprint>,
    ) -> Result<CallToolResult, ErrorData> {
        fingerprint_file(input.file.as_path()).await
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
