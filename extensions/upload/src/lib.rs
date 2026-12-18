//! The upload flow of SEP-3635, using the SEP-3371 builders and middleware.
//! A single-file tool keeps the example focused on the two tools/call rounds.

mod client;
mod server;
mod transfer;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
pub use client::{UPLOAD_STOPPED, client_extension, client_transport, fingerprint};
use rmcp::model::{JsonObject, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub use server::{FingerprintTool, Storage};
use sha2::{Digest, Sha256};

pub const ID: &str = "io.modelcontextprotocol/files";
pub const TOOL: &str = "fingerprint";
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

fn tool() -> Tool {
    let schema = json!({
        "type": "object", "required": ["file"], "additionalProperties": false,
        "properties": {
            "file": {
                "type": "object", "x-mcp-file": {"maxSize": MAX_SIZE},
                "required": ["id", "mimeType", "size"], "additionalProperties": false,
                "properties": {
                    "id": {"type": "string", "minLength": 1, "maxLength": 128},
                    "name": {"type": "string", "maxLength": 255},
                    "mimeType": {"type": "string", "maxLength": 255},
                    "size": {"type": "integer", "minimum": 0},
                    "data": {"type": "string"},
                    "digest": {
                        "type": "object", "required": ["algorithm", "value"],
                        "additionalProperties": false,
                        "properties": {
                            "algorithm": {"const": "sha-256"},
                            "value": {"type": "string", "pattern": "^[A-Za-z0-9_-]{43}$"}
                        }
                    }
                }
            }
        }
    });
    Tool::new(
        TOOL,
        "Return the size and SHA-256 of the selected file",
        schema.as_object().unwrap().clone(),
    )
}
