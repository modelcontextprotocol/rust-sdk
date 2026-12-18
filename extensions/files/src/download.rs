//! A tool returns bytes. Only the Files middleware handles bearer URLs.
use std::{
    cell::Cell,
    collections::HashMap,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};

use axum::{
    extract::{Path as RoutePath, State},
    response::IntoResponse,
};
use bytes::Bytes;
use http::{StatusCode, header};
use rmcp::{
    ErrorData,
    handler::server::tool::IntoCallToolResult,
    model::{CallToolResponse, CallToolResult, ContentBlock, MetaObject, ServerResult, Tool},
};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::{
    ID, MAX_SIZE,
    server::{MAX_PENDING, TTL},
    sha256,
};

// The draft has no output schema marker. Remove this local hint from tools/list.
const DOWNLOAD_ONLY: &str = "example.org/download-only";

/// Use #[tool(meta = download_only())] when the tool always returns a file.
/// This lets middleware check the client capability before any side effects.
pub fn download_only() -> MetaObject {
    let mut meta = MetaObject::new();
    meta.insert(DOWNLOAD_ONLY.into(), true.into());
    meta
}

pub(crate) fn required(tool: &Tool) -> bool {
    tool.meta.as_ref().and_then(|m| m.get(DOWNLOAD_ONLY)) == Some(&Value::Bool(true))
}

pub(crate) fn visible(tool: &mut Tool, accepts_downloads: bool) -> bool {
    if !accepts_downloads && required(tool) {
        return false;
    }
    if let Some(meta) = &mut tool.meta
        && meta.remove(DOWNLOAD_ONLY).is_some()
        && meta.is_empty()
    {
        tool.meta = None;
    }
    true
}

/// The server-side return type for an ordinary rmcp tool.
pub struct DownloadableFile {
    name: String,
    mime_type: String,
    bytes: Bytes,
}

impl DownloadableFile {
    pub fn new(name: &str, mime_type: &str, bytes: Bytes) -> Result<Self, ErrorData> {
        if bytes.len() as u64 > MAX_SIZE
            || name.is_empty()
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
            || matches!(name, "." | "..")
            || mime_type.parse::<mime::Mime>().is_err()
        {
            return Err(ErrorData::internal_error("Invalid file for download", None));
        }
        Ok(Self {
            name: name.into(),
            mime_type: mime_type.into(),
            bytes,
        })
    }

    /// Supply a path chosen by the application, never a path from a tool argument.
    pub async fn from_path(path: impl AsRef<Path>) -> Result<Self, ErrorData> {
        let failed = || ErrorData::internal_error("Could not prepare download", None);
        let path = path.as_ref();
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(failed)?;
        let file = tokio::fs::File::open(path).await.map_err(|_| failed())?;
        let mut bytes = Vec::new();
        file.take(MAX_SIZE + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| failed())?;
        Self::new(name, "application/octet-stream", bytes.into())
    }
}

// The router converts the tool's return value inside next.run(). Keep the
// bytes local to this invocation until the final result reaches the layer.
tokio::task_local! { static OUTPUT: Cell<Option<DownloadableFile>>; }

impl IntoCallToolResult for DownloadableFile {
    fn into_call_tool_result(self) -> Result<CallToolResponse, ErrorData> {
        let description = format!("Exported {}.", self.name);
        OUTPUT
            .try_with(|out| out.set(Some(self)))
            .map_err(|_| ErrorData::internal_error("No download context for this tool", None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(description)]).into())
    }
}

#[derive(Clone, Default)]
pub(crate) struct Downloads(Arc<Mutex<HashMap<Uuid, (Instant, Bytes)>>>);

impl Downloads {
    pub(crate) async fn dispatch(
        &self,
        address: SocketAddr,
        handler: impl Future<Output = Result<ServerResult, ErrorData>>,
    ) -> Result<ServerResult, ErrorData> {
        OUTPUT
            .scope(Cell::new(None), async {
                let mut reply = handler.await?;
                if let ServerResult::CallToolResult(result) = &mut reply
                    && result.is_error != Some(true)
                    && let Some(file) = OUTPUT.with(Cell::take)
                {
                    let token = Uuid::new_v4();
                    let target = json!({
                        "url": format!("http://{address}/downloads/{token}"),
                        "credentials": "omit", "name": file.name, "mimeType": file.mime_type,
                        "size": file.bytes.len(),
                        "digest": {"algorithm": "sha-256", "value": sha256(&file.bytes)},
                        "expiresAt": (jiff::Timestamp::now() + TTL).to_string(),
                    });
                    let mut slots = self.0.lock().unwrap();
                    slots.retain(|_, (expires, _)| *expires > Instant::now());
                    if slots.len() >= MAX_PENDING {
                        return Err(ErrorData::internal_error("Download store full", None));
                    }
                    slots.insert(token, (Instant::now() + TTL, file.bytes));
                    result
                        .meta
                        .get_or_insert_default()
                        .insert(ID.into(), json!({"downloads": [target]}));
                }
                Ok(reply)
            })
            .await
    }
}

// Each random URL permits one GET. Never interpret the file name as a path.
pub(crate) async fn retrieve(
    State(downloads): State<Downloads>,
    RoutePath(token): RoutePath<Uuid>,
) -> Result<impl IntoResponse, StatusCode> {
    let (_, bytes) = downloads
        .0
        .lock()
        .unwrap()
        .remove(&token)
        .filter(|(expires, _)| *expires > Instant::now())
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_DISPOSITION, "attachment"),
        ],
        bytes,
    ))
}
