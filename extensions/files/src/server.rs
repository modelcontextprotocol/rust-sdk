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
    routing::{get, put},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use bytes::Bytes;
use http::StatusCode;
use rmcp::{
    ErrorData, RoleServer,
    extension::{Extension, Middleware, MiddlewareFuture, Next, ReceiveContext},
    model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ClientRequest,
        InputRequiredResult, MetaObject, ProtocolVersion, ServerResult, Tool,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};
use uuid::Uuid;

use crate::{
    FileInput, ID, MAX_INLINE, MAX_SIZE,
    download::{self, Downloads},
    settings, sha256, supports_upload,
    uploaded_file::with_file,
};

const STATE_PREFIX: &str = "io.modelcontextprotocol/files:";
pub(crate) const TTL: Duration = Duration::from_secs(120);
pub(crate) const MAX_PENDING: usize = 8;

struct Pending {
    tool: Tool,
    arguments: Value,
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
    downloads: Downloads,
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
        let downloads = Downloads::default();
        let app = Router::new()
            .route(
                "/downloads/{token}",
                get(download::retrieve).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .with_state(downloads.clone())
            .route("/uploads/{token}", put(stage))
            .layer(DefaultBodyLimit::max(MAX_SIZE as usize))
            .with_state(slots.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self {
            address,
            slots,
            downloads,
            task,
        })
    }

    /// Discover file arguments from the active handler on each call.
    pub fn extension(&self) -> Extension<RoleServer> {
        let mut caps = settings();
        caps.insert("maxInlineBytes".into(), MAX_INLINE.into());
        Extension::new(ID, caps).layer(Files {
            address: self.address,
            slots: self.slots.clone(),
            downloads: self.downloads.clone(),
        })
    }
}

fn file_fields(tool: &Tool) -> impl Iterator<Item = &str> {
    tool.input_schema
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, schema)| schema.get("x-mcp-file").is_some())
        .map(|(name, _)| name.as_str())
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

struct Files {
    address: SocketAddr,
    slots: Slots,
    downloads: Downloads,
}

enum Step {
    Pass,
    RequestUpload(InputRequiredResult),
    Reject(&'static str),
    Run(Bytes, Value),
}

fn invalid_state() -> ErrorData {
    ErrorData::invalid_params("Invalid or expired upload state", None)
}

// Match JSON Schema instance equality for numbers such as 3 and 3.0,
// including inside the tool's other arguments. Never round a large integer.
fn arguments(params: &CallToolRequestParams) -> Value {
    fn normalize(value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(normalize),
            Value::Object(map) => map.values_mut().for_each(normalize),
            Value::Number(n) if n.is_f64() => {
                let f = n.as_f64().unwrap();
                if f.fract() == 0.0
                    && let Some(i) = serde_json::Number::from_i128(f as i128)
                {
                    *n = i;
                }
            }
            _ => {}
        }
    }
    let mut args = Value::Object(params.arguments.clone().unwrap_or_default());
    normalize(&mut args);
    args
}

fn metadata(value: &Value) -> Option<FileInput> {
    let file = value.as_object()?;
    if file.values().any(|v| v.is_null()) {
        return None;
    }
    let file: FileInput = serde_json::from_value(value.clone()).ok()?;
    if file.size > MAX_SIZE
        || !(1..=128).contains(&file.id.chars().count())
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

impl Files {
    fn prepare(
        &self,
        params: &CallToolRequestParams,
        tool: Option<&Tool>,
        ctx: &RequestContext<RoleServer>,
        can_download: bool,
    ) -> Result<Step, ErrorData> {
        let mut fields = tool.into_iter().flat_map(file_fields);
        let field = fields.next();
        let state = params.request_state.as_deref();
        let check_download = || {
            if !can_download && tool.is_some_and(download::required) {
                let mut required = ClientCapabilities::default();
                let settings = rmcp::model::JsonObject::from_iter([("download".into(), json!({}))]);
                required.extensions = Some([(ID.into(), settings)].into());
                return Err(ErrorData::missing_required_client_capability(required));
            }
            Ok(())
        };
        // On a Files retry, invalidate a changed definition before checking
        // capabilities, even when the replacement is now download-only.
        if !state.is_some_and(|s| s.starts_with(STATE_PREFIX)) {
            check_download()?;
            if field.is_none() {
                return Ok(Step::Pass);
            }
        }
        if params.input_responses.is_some()
            || ctx.protocol_version() != Some(ProtocolVersion::V_2026_07_28)
        {
            return Err(invalid_state());
        }

        let args = arguments(params);
        let run = |bytes| {
            let value = params
                .arguments
                .as_ref()
                .and_then(|a| a.get(field?))
                .ok_or_else(invalid_state)?;
            Ok(Step::Run(bytes, value.clone()))
        };
        if let Some(state) = state {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots
                .get(state)
                .filter(|s| s.expires > Instant::now() && params.name == s.tool.name)
                .ok_or_else(invalid_state)?;
            // Check the whole definition, even if the file field has not changed.
            // Discard the target and bytes so restoring a tool cannot revive this state.
            if tool != Some(&slot.tool) {
                slots.remove(state);
                return Err(invalid_state());
            }
            check_download()?;
            if args != slot.arguments {
                return Err(invalid_state());
            }
            let Some(bytes) = slot.bytes.clone() else {
                return Ok(Step::Reject("File has not arrived"));
            };
            let slot = slots.remove(state).unwrap();
            drop(slots);
            if !verified(&slot.file, &bytes) {
                return Ok(Step::Reject("File verification failed"));
            }
            return run(bytes);
        }

        let tool = tool
            .filter(|t| t.name == params.name)
            .ok_or_else(invalid_state)?;
        let field = field.ok_or_else(invalid_state)?;
        if fields.next().is_some() {
            return Ok(Step::Reject("This example accepts one file per tool"));
        }
        let Some(file) = metadata(&args[field]) else {
            return Ok(Step::Reject("Invalid metadata or file too large"));
        };
        if file.size == 0 || file.data.is_some() {
            let encoded = file.data.as_deref().unwrap_or_default();
            if file.size <= MAX_INLINE
                && encoded.len() <= MAX_INLINE.div_ceil(3) as usize * 4
                && let Ok(bytes) = STANDARD.decode(encoded).map(Bytes::from)
                && verified(&file, &bytes)
            {
                return run(bytes);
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
        let state = format!("{STATE_PREFIX}{}", Uuid::new_v4());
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
                tool: tool.clone(),
                arguments: args,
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

impl Middleware<RoleServer> for Files {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        ctx: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        Box::pin(async move {
            if !matches!(
                &request,
                ClientRequest::ListToolsRequest(_) | ClientRequest::CallToolRequest(_)
            ) {
                return next.run(request).await;
            }
            let caps = ctx.client_capabilities().and_then(|c| c.extensions);
            let files = caps
                .as_ref()
                .and_then(|e| e.get(ID))
                .filter(|v| !v.contains_key("revision"));
            let can_download = ctx.protocol_version() == Some(ProtocolVersion::V_2026_07_28)
                && files
                    .and_then(|v| v.get("download"))
                    .is_some_and(Value::is_object);

            let ClientRequest::CallToolRequest(call) = &request else {
                let mut reply = next.run(request).await?;
                if let ServerResult::ListToolsResult(list) = &mut reply {
                    list.tools.retain_mut(|tool| {
                        (files.is_some() || file_fields(tool).next().is_none())
                            && download::visible(tool, can_download)
                    });
                }
                return Ok(reply);
            };
            let tool = ctx.get_tool(&call.params.name).await?;
            let step = self.prepare(&call.params, tool.as_ref(), &ctx, can_download)?;
            let handler = async move {
                match step {
                    Step::Pass => next.run(request).await,
                    Step::RequestUpload(input) => Ok(ServerResult::InputRequiredResult(input)),
                    Step::Reject(reason) => Ok(ServerResult::CallToolResult(
                        CallToolResult::structured_error(json!({"error": reason})),
                    )),
                    Step::Run(bytes, value) => {
                        with_file(value, bytes, async move { next.run(request).await }).await
                    }
                }
            };
            if can_download {
                self.downloads.dispatch(self.address, handler).await
            } else {
                handler.await
            }
        })
    }
}
