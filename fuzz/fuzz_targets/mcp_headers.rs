//! Sends `tools/call` requests with arbitrary `Mcp-Method`, `Mcp-Name` and
//! `Mcp-Param-*` headers through `StreamableHttpService::handle`.
//!
//! Headers that match the body must be accepted. Headers that are missing or
//! carry another value must be rejected, or a proxy that routes on them could be
//! misled about the body.
#![no_main]

use std::{io, sync::LazyLock};

use base64::{Engine, prelude::BASE64_STANDARD};
use bytes::Bytes;
use http::{HeaderValue, Request};
use http_body_util::{BodyExt, Full};
use libfuzzer_sys::{
    arbitrary::{self, Arbitrary},
    fuzz_target,
};
use rmcp::{
    ServerHandler,
    model::{ServerCapabilities, ServerConfig, Tool},
    transport::{
        StreamableHttpServerConfig, StreamableHttpService,
        streamable_http_server::session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

const METHOD: &str = "tools/call";
const TOOL: &str = "deploy";
const HEADER_MISMATCH: i64 = -32020;

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime must build")
});

static SERVICE: LazyLock<StreamableHttpService<Server, LocalSessionManager>> =
    LazyLock::new(|| {
        StreamableHttpService::new(
            || Ok::<_, io::Error>(Server),
            Default::default(),
            StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true),
        )
    });

static DEPLOY_TOOL: LazyLock<Tool> = LazyLock::new(|| {
    let schema = json!({
        "type": "object",
        "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" },
            "replicas": { "type": "integer", "x-mcp-header": "Replicas" }
        }
    });
    let Value::Object(schema) = schema else {
        unreachable!("schema is an object");
    };
    Tool::new(TOOL, "", schema)
});

struct Server;

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        (name == TOOL).then(|| DEPLOY_TOOL.clone())
    }
}

#[derive(Arbitrary, Debug)]
enum Header<'a> {
    Matching,
    Missing,
    Encoded(&'a str),
    Raw(&'a [u8]),
}

impl Header<'_> {
    /// The header value to send, or `Err` if it is not a legal HTTP header value.
    fn value(&self, body: &str) -> Result<Option<HeaderValue>, http::Error> {
        let encode = |text: &str| format!("=?base64?{}?=", BASE64_STANDARD.encode(text));
        Ok(match self {
            Self::Matching => Some(HeaderValue::try_from(encode(body))?),
            Self::Missing => None,
            Self::Encoded(text) => Some(HeaderValue::try_from(encode(text))?),
            Self::Raw(bytes) => Some(HeaderValue::from_bytes(bytes)?),
        })
    }

    /// Whether the header is known to agree with `body`; `None` for raw bytes.
    fn agrees_with(&self, body: &str) -> Option<bool> {
        match self {
            Self::Matching => Some(true),
            Self::Missing => Some(false),
            Self::Encoded(text) => Some(*text == body),
            Self::Raw(_) => None,
        }
    }
}

#[derive(Arbitrary, Debug)]
struct Input<'a> {
    /// `None` sends the method of the body.
    method_header: Option<&'a [u8]>,
    name_header: Header<'a>,
    region_header: Header<'a>,
    replicas_header: Header<'a>,
    region: &'a str,
    replicas: i64,
}

fuzz_target!(|input: Input<'_>| {
    let Ok(request) = build_request(&input) else {
        return;
    };
    let accepted = RUNTIME.block_on(async {
        let response = SERVICE.handle(request).await;
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body must be readable")
            .to_bytes();
        let body: Value = serde_json::from_slice(&body).expect("response must be JSON");
        body["error"]["code"] != HEADER_MISMATCH
    });

    let replicas = input.replicas.to_string();
    let replicas_agree = match input.replicas_header {
        // Integers compare by value, so `42.0` also matches `42`.
        Header::Encoded(text) if text != replicas && text.contains('.') => None,
        ref header => header.agrees_with(&replicas),
    };
    let checks = [
        Some(
            input
                .method_header
                .is_none_or(|method| method == METHOD.as_bytes()),
        ),
        input.name_header.agrees_with(TOOL),
        input.region_header.agrees_with(input.region),
        replicas_agree,
    ];
    if checks.contains(&Some(false)) {
        assert!(!accepted, "mismatched headers must be rejected");
    } else if !checks.contains(&None) {
        assert!(accepted, "matching headers must be accepted");
    }
});

fn build_request(input: &Input<'_>) -> Result<Request<Full<Bytes>>, http::Error> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": METHOD,
        "params": {
            "name": TOOL,
            "arguments": { "region": input.region, "replicas": input.replicas }
        }
    });
    let mut request = Request::post("/")
        .header("Host", "localhost")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header(
            "Mcp-Method",
            input.method_header.unwrap_or(METHOD.as_bytes()),
        );
    for (name, value) in [
        ("Mcp-Name", input.name_header.value(TOOL)?),
        ("Mcp-Param-Region", input.region_header.value(input.region)?),
        (
            "Mcp-Param-Replicas",
            input.replicas_header.value(&input.replicas.to_string())?,
        ),
    ] {
        if let Some(value) = value {
            request = request.header(name, value);
        }
    }
    request.body(Full::new(Bytes::from(body.to_string())))
}
