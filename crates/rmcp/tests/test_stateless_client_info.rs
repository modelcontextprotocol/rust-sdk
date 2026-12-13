//! Tests that stateless HTTP requests expose the client's real identity and
//! capabilities through `Peer::peer_info()`.
#![cfg(not(feature = "local"))]

use std::sync::{Arc, Mutex};

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        Implementation, InitializeRequestParams, InitializeResult, ListToolsResult,
        PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

type Captured = Arc<Mutex<Option<Arc<InitializeRequestParams>>>>;

#[derive(Clone)]
struct CapturePeerInfo(Captured);

impl CapturePeerInfo {
    fn capture(&self, context: &RequestContext<RoleServer>) {
        *self.0.lock().unwrap() = context.peer.peer_info();
    }
}

impl ServerHandler for CapturePeerInfo {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn initialize(
        &self,
        _request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        self.capture(&context);
        Ok(self.get_info())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.capture(&context);
        Ok(ListToolsResult::default())
    }
}

async fn spawn_server() -> (reqwest::Client, String, Captured, CancellationToken) {
    let captured = Captured::default();
    let ct = CancellationToken::new();
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_sse_keep_alive(None)
        .with_cancellation_token(ct.clone())
        .with_json_response(true);
    let service: StreamableHttpService<CapturePeerInfo, LocalSessionManager> =
        StreamableHttpService::new(
            {
                let captured = captured.clone();
                move || Ok(CapturePeerInfo(captured.clone()))
            },
            Default::default(),
            config,
        );

    let router = axum::Router::new().route_service("/mcp", service);
    let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp_listener.local_addr().unwrap();
    tokio::spawn({
        let ct = ct.clone();
        async move {
            let _ = axum::serve(tcp_listener, router)
                .with_graceful_shutdown(async move { ct.cancelled_owned().await })
                .await;
        }
    });

    (
        reqwest::Client::new(),
        format!("http://{addr}/mcp"),
        captured,
        ct,
    )
}

#[tokio::test]
async fn stateless_initialize_exposes_client_info_without_meta() {
    let (client, url, captured, ct) = spawn_server().await;

    let params = json!({
        "_meta": {"secret": "do-not-log"},
        "protocolVersion": "2025-06-18",
        "capabilities": {"roots": {}},
        "clientInfo": {"name": "init-client", "version": "1.2.3"}
    });
    let mut expected: InitializeRequestParams = serde_json::from_value(params.clone()).unwrap();
    expected.meta = None;

    client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": params
        }))
        .send()
        .await
        .expect("send initialize")
        .error_for_status()
        .expect("server accepts initialize");

    let peer_info = captured.lock().unwrap().clone();
    assert_eq!(peer_info.as_deref(), Some(&expected));
    ct.cancel();
}

#[tokio::test]
async fn stateless_request_exposes_client_info_from_meta() {
    let (client, url, captured, ct) = spawn_server().await;

    let capabilities = json!({"roots": {}});
    let expected = InitializeRequestParams::new(
        serde_json::from_value(capabilities.clone()).unwrap(),
        Implementation::new("meta-client", "4.5.6"),
    )
    .with_protocol_version(ProtocolVersion::V_2026_07_28);

    client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": {
                        "name": "meta-client",
                        "version": "4.5.6"
                    },
                    "io.modelcontextprotocol/clientCapabilities": capabilities
                }
            }
        }))
        .send()
        .await
        .expect("send tools/list")
        .error_for_status()
        .expect("server accepts tools/list");

    let peer_info = captured.lock().unwrap().clone();
    assert_eq!(peer_info.as_deref(), Some(&expected));
    ct.cancel();
}
