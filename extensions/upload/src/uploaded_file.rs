//! Adapt a wire FileInput to a temporary path for an ordinary rmcp tool.
use std::{
    borrow::Cow,
    io::Write,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use rmcp::{
    ErrorData,
    schemars::{JsonSchema, Schema, SchemaGenerator},
};
use serde::{Deserialize, Deserializer, de};
use serde_json::Value;
use tempfile::{NamedTempFile, TempPath};

use crate::MAX_SIZE;

/// A verified local file. Only the extension can supply its path, and only
/// while the tool is executing. Copy it before returning if you need to keep it.
pub struct UploadedFile(PathBuf);

impl UploadedFile {
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl JsonSchema for UploadedFile {
    fn schema_name() -> Cow<'static, str> {
        "UploadedFile".into()
    }
    fn inline_schema() -> bool {
        true
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        rmcp::schemars::json_schema!({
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
        })
    }
}

// rmcp deserializes Parameters<T> within next.run(). Keep the path out of JSON
// and bind the original wire value to this invocation, even across awaits.
tokio::task_local! { static VERIFIED: (Value, TempPath); }

impl<'de> Deserialize<'de> for UploadedFile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        VERIFIED
            .try_with(|(original, path)| (original == &value).then(|| Self(path.to_path_buf())))
            .ok()
            .flatten()
            .ok_or_else(|| de::Error::custom("Expected a verified upload"))
    }
}

/// Drop the file with the handler future, including on errors or cancellation.
pub(crate) async fn with_file<T>(
    value: Value,
    bytes: Bytes,
    handler: impl Future<Output = Result<T, ErrorData>>,
) -> Result<T, ErrorData> {
    // The generated name is unrelated to FileInput.name. A cancelled write
    // still drops its file guard when the blocking task finishes.
    let failed = || ErrorData::internal_error("Could not create a temporary upload", None);
    let path = tokio::task::spawn_blocking(move || -> std::io::Result<TempPath> {
        let mut temp = NamedTempFile::new()?;
        temp.write_all(&bytes)?;
        Ok(temp.into_temp_path())
    })
    .await
    .map_err(|_| failed())?
    .map_err(|_| failed())?;
    VERIFIED.scope((value, path), handler).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_removes_the_path() {
        let value = serde_json::json!({"id":"f","size":1,"mimeType":"text/plain"});
        assert!(serde_json::from_value::<UploadedFile>(value.clone()).is_err());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(with_file(
            value.clone(),
            Bytes::from_static(b"x"),
            async move {
                let file: UploadedFile = serde_json::from_value(value).unwrap();
                tx.send(file.as_path().to_owned()).unwrap();
                std::future::pending::<Result<(), ErrorData>>().await
            },
        ));
        let path = rx.await.unwrap();
        assert!(path.is_file());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!path.try_exists().unwrap());
    }
}
