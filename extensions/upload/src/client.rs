//! The host selects the bytes and the allowed origin. A server can choose neither.
use std::{cell::Cell, net::SocketAddr};

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures::{StreamExt, future};
use rmcp::{
    Peer, RoleClient, Service,
    ServiceError::{self, UnexpectedResponse},
    extension::{Extension, Middleware, MiddlewareFuture, Next},
    model::{
        CallToolRequestParams, CallToolResult, ClientRequest, JsonObject, ProtocolVersion,
        ServerResult,
    },
    service::{RunningService, RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{Transport, async_rw::JsonRpcMessageCodec, sink_stream::SinkStreamTransport},
};
use serde_json::{Value, json};
use tokio::io::{DuplexStream, split};
use tokio_util::codec::{FramedRead, FramedWrite};
use uuid::Uuid;

use crate::{
    FileDigest, FileInput, ID, MAX_INLINE, MAX_SIZE, TOOL, settings, sha256, supports_upload,
    transfer,
};

pub fn client_extension(origin: SocketAddr) -> Extension<RoleClient> {
    Extension::new(ID, settings()).layer(Sender(origin))
}

struct Sender(SocketAddr);

/// Only this local failure guarantees the host has withheld the upload retry.
pub const UPLOAD_STOPPED: &str =
    "Upload stopped. The tool did not run. Storage may have received bytes.";

// Never look up a path supplied by the model. Scope a single approval to a single call.
tokio::task_local! { static SELECTED: Cell<Option<(FileInput, Bytes)>>; }

/// Call the example's single-file tool with content already approved by the host.
pub async fn fingerprint<S: Service<RoleClient>>(
    client: &RunningService<RoleClient, S>,
    name: &str,
    bytes: Bytes,
) -> Result<CallToolResult, ServiceError> {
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
    let tools = client.list_tools(None).await?;
    let tool = tools
        .tools
        .iter()
        .find(|t| t.name == TOOL)
        .ok_or(UnexpectedResponse)?;
    let limit = tool
        .input_schema
        .get("properties")
        .and_then(|p| p.pointer("/file/x-mcp-file/maxSize"))
        .and_then(Value::as_u64)
        .ok_or(UnexpectedResponse)?;
    let size = bytes.len() as u64;
    if size > limit.min(MAX_SIZE) || name.chars().count() > 255 {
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
    let args: JsonObject = JsonObject::from_iter([("file".into(), json!(file))]);
    let params = CallToolRequestParams::new(TOOL).with_arguments(args);
    let selected = (size > inline_limit).then_some((file, bytes));
    SELECTED
        .scope(
            Cell::new(selected),
            client.call_tool_with_mrtr_max_rounds(params, 2),
        )
        .await
}

impl Middleware<RoleClient> for Sender {
    fn send<'a>(
        &'a self,
        request: ClientRequest,
        _: &'a Peer<RoleClient>,
        next: Next<'a, ClientRequest, ServerResult, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ServiceError>> {
        Box::pin(async move {
            let selected = match &request {
                ClientRequest::CallToolRequest(call)
                    if call.params.name == TOOL && call.params.request_state.is_none() =>
                {
                    SELECTED
                        .try_with(|s| s.take())
                        .ok()
                        .flatten()
                        .filter(|(file, _)| {
                            call.params.arguments.as_ref().is_some_and(|args| {
                                args.len() == 1 && args.get("file") == Some(&json!(file))
                            })
                        })
                }
                _ => None,
            };
            let reply = next.run(request).await?;
            if let ServerResult::InputRequiredResult(input) = &reply
                && let Some(files) = input.meta.as_ref().and_then(|m| m.get(ID))
            {
                let stopped = || ServiceError::Cancelled {
                    reason: Some(UPLOAD_STOPPED.into()),
                };
                // Includes a second challenge, or one for an inline or empty file.
                let (file, bytes) = selected.ok_or(UnexpectedResponse)?;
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
/// The SDK maps both absent and explicit null to None. A malformed upload challenge
/// terminates this dedicated connection before it can trigger a transfer or retry.
pub fn client_transport(io: DuplexStream) -> impl Transport<RoleClient> {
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
        return None;
    }
    serde_json::from_value(wire).ok()
}
