//! The host selects the bytes and the allowed origin. A server can choose neither.
use std::{
    cell::{Cell, OnceCell},
    net::SocketAddr,
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures::{StreamExt, future};
use rmcp::{
    Peer, RoleClient, Service,
    ServiceError::{self, UnexpectedResponse},
    extension::{Extension, Middleware, MiddlewareFuture, Next},
    model::{
        CallToolRequestParams, CallToolResult, ClientRequest, CustomResult, JsonObject,
        JsonRpcResponse, ProtocolVersion, ServerResult,
    },
    service::{RunningService, RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{Transport, async_rw::JsonRpcMessageCodec, sink_stream::SinkStreamTransport},
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, split};
use tokio_util::codec::{FramedRead, FramedWrite};
use uuid::Uuid;

use crate::{
    FileDigest, FileInput, ID, MAX_INLINE, MAX_SIZE, settings, sha256, supports_upload, transfer,
};

pub fn client_extension(origin: SocketAddr) -> Extension<RoleClient> {
    let mut caps = settings();
    caps.insert("download".into(), json!({}));
    Extension::new(ID, caps).layer(Sender(origin))
}

struct Sender(SocketAddr);

/// The verified local copy is removed with this handle.
pub struct DownloadedFile {
    _directory: tempfile::TempDir,
    path: PathBuf,
}

impl DownloadedFile {
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    async fn save(bytes: Bytes) -> Result<Self, ServiceError> {
        tokio::task::spawn_blocking(move || -> std::io::Result<Self> {
            let mut builder = tempfile::Builder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            let directory = builder.tempdir()?;
            // Neither the path nor its permissions come from the server.
            let path = directory.path().join("file");
            let mut file = std::fs::File::create_new(&path)?;
            std::io::Write::write_all(&mut file, &bytes)?;
            Ok(Self {
                _directory: directory,
                path,
            })
        })
        .await
        .map_err(|_| UnexpectedResponse)?
        .map_err(|_| UnexpectedResponse)
    }
}

// Only a host that opts into this particular call authorizes a GET.
tokio::task_local! { static DOWNLOAD: OnceCell<(SocketAddr, Value)>; }

/// Wrap one tool call. A failed download never repeats the tool.
pub async fn receive_file(
    call: impl Future<Output = Result<CallToolResult, ServiceError>>,
) -> Result<(CallToolResult, Option<DownloadedFile>), ServiceError> {
    let mut scope = std::pin::pin!(DOWNLOAD.scope(OnceCell::new(), call));
    let result = scope.as_mut().await?;
    // Wait for the entire middleware stack to succeed. A second target or an
    // outer layer rejecting the result must not trigger even the first GET.
    let target = scope.as_mut().take_value().and_then(OnceCell::into_inner);
    let file = match target {
        Some((origin, target)) if result.is_error != Some(true) => {
            Some(DownloadedFile::save(transfer::fetch(origin, &target).await?).await?)
        }
        _ => None,
    };
    Ok((result, file))
}

/// Only this local failure guarantees the host has withheld the upload retry.
pub const UPLOAD_STOPPED: &str =
    "Upload stopped. The tool did not run. Storage may have received bytes.";

struct Selection {
    tool: String,
    arguments: JsonObject,
    file: FileInput,
    bytes: Bytes,
}

// Never look up a path supplied by the model. Scope a single approval to a single call.
tokio::task_local! { static SELECTED: Cell<Option<Selection>>; }

/// Fill one top-level file argument with content approved by the host.
/// Supply the tool name and any other arguments in `params`.
pub async fn call_with_file<S: Service<RoleClient>>(
    client: &RunningService<RoleClient, S>,
    mut params: CallToolRequestParams,
    field: &str,
    name: &str,
    bytes: Bytes,
) -> Result<CallToolResult, ServiceError> {
    let args = params.arguments.get_or_insert_default();
    if args.contains_key(field)
        || params.request_state.is_some()
        || params.input_responses.is_some()
    {
        return Err(UnexpectedResponse);
    }
    let peer = client.peer_info().ok_or(UnexpectedResponse)?;
    let caps = peer
        .capabilities
        .extensions
        .as_ref()
        .and_then(|ext| ext.get(ID))
        .filter(|caps| {
            peer.protocol_version == ProtocolVersion::V_2026_07_28 && supports_upload(caps)
        })
        .ok_or(UnexpectedResponse)?;
    let inline_limit = caps
        .get("maxInlineBytes")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(MAX_INLINE);
    let tools = client.list_all_tools().await?;
    let descriptor = tools
        .iter()
        .find(|t| t.name == params.name)
        .and_then(|t| t.input_schema.get("properties"))
        .and_then(|properties| properties.get(field))
        .and_then(|property| property.get("x-mcp-file"))
        .and_then(Value::as_object)
        .ok_or(UnexpectedResponse)?;
    let size = bytes.len() as u64;
    if size > MAX_SIZE
        || name.chars().count() > 255
        || descriptor
            .get("maxSize")
            .is_some_and(|v| v.as_f64().is_none_or(|max| size as f64 > max))
    {
        return Err(UnexpectedResponse);
    }
    let file = FileInput {
        id: Uuid::new_v4().to_string(),
        name: Some(name.into()),
        mime_type: "application/octet-stream".into(),
        size,
        digest: Some(FileDigest {
            algorithm: "sha-256".into(),
            value: sha256(&bytes),
        }),
        data: (size > 0 && size <= inline_limit).then(|| STANDARD.encode(&bytes)),
    };
    args.insert(field.to_owned(), json!(file));
    let selected = (size > inline_limit).then(|| Selection {
        tool: params.name.to_string(),
        arguments: args.clone(),
        file,
        bytes,
    });
    SELECTED
        .scope(
            Cell::new(selected),
            client.call_tool_with_mrtr_max_rounds(params, 2),
        )
        .await
}

fn capture_download(
    origin: SocketAddr,
    peer: &Peer<RoleClient>,
    reply: &mut ServerResult,
) -> Result<(), ServiceError> {
    // rmcp can recover metadata-only tool results from these two variants.
    // A download must also have content describing it.
    let result = match reply {
        ServerResult::TaskAckResult(ack)
            if ack.meta.as_ref().is_some_and(|m| m.contains_key(ID)) =>
        {
            return Err(UnexpectedResponse);
        }
        ServerResult::CustomResult(raw) if raw.0["_meta"].get(ID).is_some() => {
            return Err(UnexpectedResponse);
        }
        ServerResult::CallToolResult(result) => result,
        _ => return Ok(()),
    };
    // Strip targets on every call, including when the host declines the file.
    let Some(files) = result.meta.as_mut().and_then(|m| m.remove(ID)) else {
        return Ok(());
    };
    if result.meta.as_ref().is_some_and(|m| m.is_empty()) {
        result.meta = None;
    }
    if result.content.is_empty() {
        return Err(UnexpectedResponse);
    }
    if result.is_error == Some(true) || DOWNLOAD.try_with(|_| ()).is_err() {
        return Ok(());
    }
    let info = peer.peer_info().ok_or(UnexpectedResponse)?;
    if info.protocol_version != ProtocolVersion::V_2026_07_28
        || info
            .capabilities
            .extensions
            .as_ref()
            .and_then(|e| e.get(ID))
            .is_none_or(|s| s.contains_key("revision"))
    {
        return Err(UnexpectedResponse);
    }
    let [target] = files["downloads"]
        .as_array()
        .ok_or(UnexpectedResponse)?
        .as_slice()
    else {
        return Err(UnexpectedResponse);
    };
    DOWNLOAD
        .with(|slot| slot.set((origin, target.clone())))
        .map_err(|_| UnexpectedResponse)
}

impl Middleware<RoleClient> for Sender {
    fn send<'a>(
        &'a self,
        request: ClientRequest,
        peer: &'a Peer<RoleClient>,
        next: Next<'a, ClientRequest, ServerResult, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ServiceError>> {
        Box::pin(async move {
            let selected = match &request {
                ClientRequest::CallToolRequest(call)
                    if call.params.request_state.is_none()
                        && call.params.input_responses.is_none() =>
                {
                    SELECTED
                        .try_with(Cell::take)
                        .ok()
                        .flatten()
                        .filter(|selection| {
                            call.params.name == selection.tool
                                && call.params.arguments.as_ref() == Some(&selection.arguments)
                        })
                }
                _ => None,
            };
            let tool_call = matches!(request, ClientRequest::CallToolRequest(_));
            let mut reply = next.run(request).await?;
            if tool_call {
                capture_download(self.0, peer, &mut reply)?;
            }
            if let ServerResult::InputRequiredResult(input) = &reply
                && let Some(files) = input.meta.as_ref().and_then(|m| m.get(ID))
            {
                let stopped = || ServiceError::Cancelled {
                    reason: Some(UPLOAD_STOPPED.into()),
                };
                // Includes a second challenge, or one for an inline or empty file.
                let Selection { file, bytes, .. } = selected.ok_or(UnexpectedResponse)?;
                let [target] = files["uploads"].as_array().ok_or_else(stopped)?.as_slice() else {
                    return Err(stopped());
                };
                if input.input_requests.is_some() || input.request_state.is_none() {
                    return Err(stopped());
                }
                // rmcp drives the state-only retry as soon as this result returns.
                transfer::send(self.0, target, &file, bytes)
                    .await
                    .map_err(|_| stopped())?;
            }
            Ok(reply)
        })
    }
}

/// This example's newline transport checks member presence before typed decoding.
/// Typed decoding maps both absence and explicit null to `None`. Preserve an
/// invalid challenge as a custom result so only that call fails, without a retry.
pub fn client_transport(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
) -> impl Transport<RoleClient> {
    let (rx, tx) = split(io);
    let sink = FramedWrite::new(
        tx,
        JsonRpcMessageCodec::<TxJsonRpcMessage<RoleClient>>::new(),
    );
    let stream = FramedRead::new(
        rx,
        JsonRpcMessageCodec::<Value>::new_with_max_length(64 * 1024),
    )
    .scan((), |_, frame| future::ready(frame.ok().and_then(decode)));
    SinkStreamTransport::new(sink, stream)
}

fn decode(wire: Value) -> Option<RxJsonRpcMessage<RoleClient>> {
    let result = &wire["result"];
    if result["resultType"] == "input_required"
        && result["_meta"].get(ID).is_some()
        && result.get("inputRequests").is_some()
    {
        let response: JsonRpcResponse<Value> = serde_json::from_value(wire).ok()?;
        return Some(RxJsonRpcMessage::<RoleClient>::response(
            ServerResult::CustomResult(CustomResult(response.result)),
            response.id,
        ));
    }
    serde_json::from_value(wire).ok()
}
