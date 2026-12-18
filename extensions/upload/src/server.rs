//! The target and MCP server share a bounded staging area, never the client's file handle.
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{DefaultBodyLimit, Path, State},
    routing::put,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use bytes::Bytes;
use http::StatusCode;
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    extension::{Extension, Middleware, MiddlewareFuture, Next},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientRequest,
        InputRequiredResult, ListToolsResult, MetaObject, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig, ServerResult,
    },
    service::RequestContext,
};
use serde_json::json;
use tokio::{net::TcpListener, task::JoinHandle};
use uuid::Uuid;

use crate::{FileInput, ID, MAX_INLINE, MAX_SIZE, TOOL, settings, sha256, supports_upload, tool};

const TTL: Duration = Duration::from_secs(120);
const MAX_PENDING: usize = 8;

struct Pending {
    file: FileInput,
    token: Uuid,
    expires: Instant,
    bytes: Option<Bytes>,
}

type Slots = Arc<Mutex<HashMap<String, Pending>>>;

/// Run a loopback-only, single-principal target for the lifetime of this handle.
pub struct Storage {
    pub address: SocketAddr,
    slots: Slots,
    task: JoinHandle<std::io::Result<()>>,
}

impl Drop for Storage {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Storage {
    pub async fn bind() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let slots = Slots::default();
        let app = Router::new()
            .route("/uploads/{token}", put(stage))
            .layer(DefaultBodyLimit::max(MAX_SIZE as usize))
            .with_state(slots.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self {
            address,
            slots,
            task,
        })
    }

    pub fn extension(&self) -> Extension<RoleServer> {
        let mut caps = settings();
        caps.insert("maxInlineBytes".into(), MAX_INLINE.into());
        Extension::new(ID, caps).layer(Uploads {
            address: self.address,
            slots: self.slots.clone(),
        })
    }
}

async fn stage(State(slots): State<Slots>, Path(token): Path<Uuid>, body: Bytes) -> StatusCode {
    let mut slots = slots.lock().unwrap();
    let Some(slot) = slots
        .values_mut()
        .find(|s| s.token == token && s.expires > Instant::now())
    else {
        return StatusCode::NOT_FOUND;
    };
    if slot.bytes.is_some() {
        return StatusCode::CONFLICT;
    }
    if body.len() as u64 != slot.file.size {
        return StatusCode::BAD_REQUEST;
    }
    slot.bytes = Some(body);
    StatusCode::NO_CONTENT
}

struct Uploads {
    address: SocketAddr,
    slots: Slots,
}

// Local to this invocation of the handler, including across awaits.
tokio::task_local! { static VERIFIED: Bytes; }

enum Step {
    RequestUpload(InputRequiredResult),
    Reject(&'static str),
    Run(Bytes),
}

fn invalid_state() -> ErrorData {
    ErrorData::invalid_params("Invalid or expired upload state", None)
}

fn metadata(params: &CallToolRequestParams) -> Option<FileInput> {
    let args = params.arguments.as_ref()?;
    let mut file = args.get("file")?.as_object()?.clone();
    if args.len() != 1 || file.values().any(|v| v.is_null()) {
        return None;
    }
    // A JSON integer can also be spelled 1.0.
    let size = file.get("size")?.as_f64()?;
    if size.fract() != 0.0 || !(0.0..=MAX_SIZE as f64).contains(&size) {
        return None;
    }
    file.insert("size".into(), (size as u64).into());
    let file: FileInput = serde_json::from_value(file.into()).ok()?;
    if !(1..=128).contains(&file.id.chars().count())
        || file.name.as_ref().is_some_and(|n| n.chars().count() > 255)
        || file.mime_type.chars().count() > 255
        || file.digest.as_ref().is_some_and(|d| {
            d.algorithm != "sha-256"
                || d.value.len() != 43
                || URL_SAFE_NO_PAD.decode(&d.value).is_err()
        })
    {
        return None;
    }
    Some(file)
}

fn verified(file: &FileInput, bytes: &Bytes) -> bool {
    bytes.len() as u64 == file.size
        && file
            .digest
            .as_ref()
            .is_none_or(|d| d.value == sha256(bytes))
}

impl Uploads {
    fn prepare(
        &self,
        params: &CallToolRequestParams,
        ctx: &RequestContext<RoleServer>,
    ) -> Result<Step, ErrorData> {
        if params.name != TOOL
            || params.input_responses.is_some()
            || ctx.protocol_version() != Some(ProtocolVersion::V_2026_07_28)
        {
            return Err(invalid_state());
        }

        if let Some(state) = &params.request_state {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots
                .get(state)
                .filter(|s| s.expires > Instant::now())
                .ok_or_else(invalid_state)?;
            if metadata(params).as_ref() != Some(&slot.file) {
                return Err(invalid_state());
            }
            let Some(bytes) = slot.bytes.clone() else {
                return Ok(Step::Reject("File has not arrived"));
            };
            // Take an immutable snapshot exactly once. Hash outside the lock.
            let slot = slots.remove(state).unwrap();
            drop(slots);
            return Ok(if verified(&slot.file, &bytes) {
                Step::Run(bytes)
            } else {
                Step::Reject("File verification failed")
            });
        }

        let Some(file) = metadata(params) else {
            return Ok(Step::Reject("Invalid metadata or file too large"));
        };
        if file.size == 0 || file.data.is_some() {
            let encoded = file.data.as_deref().unwrap_or_default();
            if file.size <= MAX_INLINE
                && encoded.len() <= MAX_INLINE.div_ceil(3) as usize * 4
                && let Ok(bytes) = STANDARD.decode(encoded).map(Bytes::from)
                && verified(&file, &bytes)
            {
                return Ok(Step::Run(bytes));
            }
            return Ok(Step::Reject("Invalid inline file"));
        }

        let caps = ctx.client_capabilities().and_then(|c| c.extensions);
        if !caps
            .as_ref()
            .and_then(|c| c.get(ID))
            .is_some_and(supports_upload)
        {
            let mut required = ClientCapabilities::default();
            required.extensions = Some([(ID.into(), settings())].into());
            return Err(ErrorData::missing_required_client_capability(required));
        }

        let mut slots = self.slots.lock().unwrap();
        slots.retain(|_, slot| slot.expires > Instant::now());
        if slots.len() >= MAX_PENDING {
            return Ok(Step::Reject("Staging area full"));
        }
        let state = Uuid::new_v4().to_string();
        let token = Uuid::new_v4();
        let mut meta = MetaObject::new();
        meta.insert(
            ID.into(),
            json!({"uploads": [{
                "fileId": file.id,
                "url": format!("http://{}/uploads/{token}", self.address),
                "credentials": "omit"
            }]}),
        );
        slots.insert(
            state.clone(),
            Pending {
                file,
                token,
                bytes: None,
                expires: Instant::now() + TTL,
            },
        );
        let input = InputRequiredResult::from_request_state(state).with_meta(meta);
        Ok(Step::RequestUpload(input))
    }
}

impl Middleware<RoleServer> for Uploads {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        ctx: &'a RequestContext<RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        Box::pin(async move {
            let ClientRequest::CallToolRequest(call) = &request else {
                return next.run(request).await;
            };
            match self.prepare(&call.params, ctx)? {
                Step::RequestUpload(input) => Ok(ServerResult::InputRequiredResult(input)),
                Step::Reject(reason) => Ok(ServerResult::CallToolResult(
                    CallToolResult::structured_error(json!({"error": reason})),
                )),
                Step::Run(bytes) => VERIFIED.scope(bytes, next.run(request)).await,
            }
        })
    }
}

/// A normal MCP tool. It only sees a file after the upload layer has verified it.
pub struct FingerprintTool;

impl ServerHandler for FingerprintTool {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let visible = ctx
            .client_capabilities()
            .and_then(|c| c.extensions)
            .is_some_and(|ext| ext.get(ID).is_some_and(|v| !v.contains_key("revision")));
        Ok(ListToolsResult::with_all_items(
            visible.then(tool).into_iter().collect(),
        ))
    }

    async fn call_tool(
        &self,
        _: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        VERIFIED
            .try_with(|bytes| {
                CallToolResult::structured(json!({
                    "size": bytes.len(), "sha256": sha256(bytes)
                }))
                .into()
            })
            .map_err(|_| ErrorData::internal_error("Missing verified file", None))
    }
}
