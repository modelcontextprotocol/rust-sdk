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
    ErrorData, RoleServer,
    extension::{Extension, Middleware, MiddlewareFuture, Next},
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
    FileInput, ID, MAX_INLINE, MAX_SIZE, settings, sha256, supports_upload,
    uploaded_file::with_file,
};

const STATE_PREFIX: &str = "io.modelcontextprotocol/files:";
const TTL: Duration = Duration::from_secs(120);
const MAX_PENDING: usize = 8;

struct Pending {
    tool: String,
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

    /// Read the same schemas as the router, including before the first tools/list.
    pub fn extension(
        &self,
        tools: impl IntoIterator<Item = Tool>,
    ) -> Result<Extension<RoleServer>, &'static str> {
        let mut fields = HashMap::new();
        for tool in tools {
            let Some(properties) = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
            else {
                continue;
            };
            for (field, schema) in properties {
                if schema.get("x-mcp-file").is_some()
                    && fields
                        .insert(tool.name.to_string(), field.clone())
                        .is_some()
                {
                    return Err("This example accepts one file per tool");
                }
            }
        }
        let mut caps = settings();
        caps.insert("maxInlineBytes".into(), MAX_INLINE.into());
        Ok(Extension::new(ID, caps).layer(Uploads {
            fields,
            address: self.address,
            slots: self.slots.clone(),
        }))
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
    fields: HashMap<String, String>,
    address: SocketAddr,
    slots: Slots,
}

enum Step {
    RequestUpload(InputRequiredResult),
    Reject(&'static str),
    Run(Bytes),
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

impl Uploads {
    fn prepare(
        &self,
        params: &CallToolRequestParams,
        field: &str,
        ctx: &RequestContext<RoleServer>,
    ) -> Result<Step, ErrorData> {
        if params.input_responses.is_some()
            || ctx.protocol_version() != Some(ProtocolVersion::V_2026_07_28)
        {
            return Err(invalid_state());
        }

        let args = arguments(params);
        if let Some(state) = &params.request_state {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots
                .get(state)
                .filter(|s| s.expires > Instant::now())
                .ok_or_else(invalid_state)?;
            if params.name != slot.tool || args != slot.arguments {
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
                tool: params.name.to_string(),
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

impl Middleware<RoleServer> for Uploads {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        ctx: &'a RequestContext<RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        Box::pin(async move {
            if matches!(&request, ClientRequest::ListToolsRequest(_)) {
                let mut reply = next.run(request).await?;
                let visible = ctx
                    .client_capabilities()
                    .and_then(|c| c.extensions)
                    .is_some_and(|ext| ext.get(ID).is_some_and(|v| !v.contains_key("revision")));
                if !visible && let ServerResult::ListToolsResult(list) = &mut reply {
                    list.tools
                        .retain(|t| !self.fields.contains_key(t.name.as_ref()));
                }
                return Ok(reply);
            }
            let ClientRequest::CallToolRequest(call) = &request else {
                return next.run(request).await;
            };
            let Some(field) = self.fields.get(call.params.name.as_ref()) else {
                // A retry must never switch from an upload tool to an ordinary tool.
                if call
                    .params
                    .request_state
                    .as_deref()
                    .is_some_and(|s| s.starts_with(STATE_PREFIX))
                {
                    return Err(invalid_state());
                }
                return next.run(request).await;
            };
            match self.prepare(&call.params, field, ctx)? {
                Step::RequestUpload(input) => Ok(ServerResult::InputRequiredResult(input)),
                Step::Reject(reason) => Ok(ServerResult::CallToolResult(
                    CallToolResult::structured_error(json!({"error": reason})),
                )),
                Step::Run(bytes) => {
                    let value = call
                        .params
                        .arguments
                        .as_ref()
                        .and_then(|a| a.get(field))
                        .ok_or_else(invalid_state)?
                        .clone();
                    with_file(value, bytes, async move { next.run(request).await }).await
                }
            }
        })
    }
}
