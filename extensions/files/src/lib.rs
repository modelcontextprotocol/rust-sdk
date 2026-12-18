//! SEP-3635 upload and download flows using SEP-3371 builders and middleware.
//! The two example tools live in examples/files/handler.rs.

mod client;
mod download;
mod server;
mod transfer;
mod uploaded_file;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
pub use client::{
    DownloadedFile, UPLOAD_STOPPED, call_with_file, client_extension, client_transport,
    receive_file,
};
pub use download::{DownloadableFile, download_only};
use rmcp::model::JsonObject;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub use server::Storage;
use sha2::{Digest, Sha256};
pub use uploaded_file::UploadedFile;

pub const ID: &str = "io.modelcontextprotocol/files";
pub const MAX_SIZE: u64 = 8 * 1024 * 1024;
pub const MAX_INLINE: u64 = 1024;

fn settings() -> JsonObject {
    JsonObject::from_iter([("upload".into(), json!({}))])
}

fn supports_upload(settings: &JsonObject) -> bool {
    !settings.contains_key("revision") && settings.get("upload").is_some_and(Value::is_object)
}

fn sha256(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(bytes))
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileInput {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    mime_type: String,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<FileDigest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct FileDigest {
    algorithm: String,
    value: String,
}
