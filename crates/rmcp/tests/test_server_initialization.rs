// cargo test --features "client" --package rmcp -- server_init
#![cfg(all(feature = "client", not(feature = "local")))]
mod common;

use std::time::Duration;

use common::handlers::TestServer;
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        ClientJsonRpcMessage, DiscoverResult, ProtocolVersion, ServerCapabilities, ServerConfig,
        ServerJsonRpcMessage, ServerResult,
    },
    service::{RequestContext, ServerInitializeError},
    transport::{IntoTransport, Transport},
};
use tokio_util::sync::CancellationToken;

fn msg(raw: &str) -> ClientJsonRpcMessage {
    serde_json::from_str(raw).expect("invalid test message JSON")
}

fn init_request() -> ClientJsonRpcMessage {
    msg(r#"{
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "0.0.1" }
        }
    }"#)
}

fn initialized_notification() -> ClientJsonRpcMessage {
    msg(r#"{ "jsonrpc": "2.0", "method": "notifications/initialized" }"#)
}

fn set_level_request(id: u64) -> ClientJsonRpcMessage {
    msg(&format!(
        r#"{{ "jsonrpc": "2.0", "id": {id}, "method": "logging/setLevel", "params": {{ "level": "info" }} }}"#
    ))
}

fn ping_request(id: u64) -> ClientJsonRpcMessage {
    msg(&format!(
        r#"{{ "jsonrpc": "2.0", "id": {id}, "method": "ping" }}"#
    ))
}

fn list_tools_request(id: u64) -> ClientJsonRpcMessage {
    msg(&format!(
        r#"{{ "jsonrpc": "2.0", "id": {id}, "method": "tools/list" }}"#
    ))
}

fn discover_request(id: u64, version: &str, complete: bool) -> ClientJsonRpcMessage {
    let capabilities = if complete {
        r#", "io.modelcontextprotocol/clientCapabilities": {}"#
    } else {
        ""
    };
    msg(&format!(
        r#"{{
            "jsonrpc": "2.0",
            "id": {id},
            "method": "server/discover",
            "params": {{
                "_meta": {{
                    "io.modelcontextprotocol/protocolVersion": "{version}",
                    "io.modelcontextprotocol/clientInfo": {{
                        "name": "test-client",
                        "version": "0.0.1"
                    }}{capabilities}
                }}
            }}
        }}"#
    ))
}

fn inline_list_tools_request(id: u64, version: &str) -> ClientJsonRpcMessage {
    msg(&format!(
        r#"{{
            "jsonrpc": "2.0",
            "id": {id},
            "method": "tools/list",
            "params": {{
                "_meta": {{
                    "io.modelcontextprotocol/protocolVersion": "{version}",
                    "io.modelcontextprotocol/clientInfo": {{
                        "name": "test-client",
                        "version": "0.0.1"
                    }},
                    "io.modelcontextprotocol/clientCapabilities": {{}}
                }}
            }}
        }}"#
    ))
}

async fn expect_response(client: &mut impl Transport<rmcp::RoleClient>) -> ServerResult {
    let response = client.receive().await.expect("expected server response");
    let ServerJsonRpcMessage::Response(response) = response else {
        panic!("expected successful response, got {response:?}");
    };
    response.result
}

#[tokio::test]
async fn discover_probe_then_initialize_selects_classic_lifecycle() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client
        .send(discover_request(1, "2026-07-28", true))
        .await
        .unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::DiscoverResult(_)
    ));
    client.send(init_request()).await.unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::InitializeResult(_)
    ));
    client.send(initialized_notification()).await.unwrap();
    client.send(list_tools_request(2)).await.unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::ListToolsResult(_)
    ));

    server_handle
        .await
        .unwrap()
        .unwrap()
        .cancel()
        .await
        .unwrap();
}

#[tokio::test]
async fn repeated_discover_probes_then_inline_request_select_inline_lifecycle() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    for id in 1..=2 {
        client
            .send(discover_request(id, "2026-07-28", true))
            .await
            .unwrap();
        assert!(matches!(
            expect_response(&mut client).await,
            ServerResult::DiscoverResult(_)
        ));
    }
    client
        .send(inline_list_tools_request(3, "2026-07-28"))
        .await
        .unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::ListToolsResult(_)
    ));

    server_handle
        .await
        .unwrap()
        .unwrap()
        .cancel()
        .await
        .unwrap();
}

#[tokio::test]
async fn malformed_discover_does_not_prevent_classic_initialize() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client
        .send(discover_request(1, "2026-07-28", false))
        .await
        .unwrap();
    assert!(matches!(
        client.receive().await.unwrap(),
        ServerJsonRpcMessage::Error(_)
    ));
    client.send(init_request()).await.unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::InitializeResult(_)
    ));
    client.send(initialized_notification()).await.unwrap();
    client.send(list_tools_request(2)).await.unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::ListToolsResult(_)
    ));

    server_handle
        .await
        .unwrap()
        .unwrap()
        .cancel()
        .await
        .unwrap();
}

#[tokio::test]
async fn unsupported_inline_request_does_not_prevent_classic_initialize() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client
        .send(discover_request(1, "2026-07-28", true))
        .await
        .unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::DiscoverResult(_)
    ));
    client
        .send(inline_list_tools_request(2, "2099-99-99"))
        .await
        .unwrap();
    assert!(matches!(
        client.receive().await.unwrap(),
        ServerJsonRpcMessage::Error(_)
    ));
    client.send(init_request()).await.unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::InitializeResult(_)
    ));

    server_handle
        .await
        .unwrap()
        .unwrap()
        .cancel()
        .await
        .unwrap();
}

#[tokio::test]
async fn bare_request_does_not_prevent_classic_initialize() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client.send(list_tools_request(1)).await.unwrap();
    assert!(matches!(
        client.receive().await.unwrap(),
        ServerJsonRpcMessage::Error(_)
    ));
    client.send(init_request()).await.unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::InitializeResult(_)
    ));

    server_handle
        .await
        .unwrap()
        .unwrap()
        .cancel()
        .await
        .unwrap();
}

struct NotifyingDiscoverServer;

impl ServerHandler for NotifyingDiscoverServer {
    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        let _ = context.peer.notify_resource_list_changed().await;
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        ))
    }
}

#[tokio::test]
async fn discover_handler_sending_notification_does_not_hang() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { NotifyingDiscoverServer.serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client
        .send(discover_request(1, "2026-07-28", true))
        .await
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), expect_response(&mut client))
        .await
        .expect("discover response timed out");
    assert!(matches!(response, ServerResult::DiscoverResult(_)));
    client.send(init_request()).await.unwrap();
    assert!(matches!(
        expect_response(&mut client).await,
        ServerResult::InitializeResult(_)
    ));

    server_handle
        .await
        .unwrap()
        .unwrap()
        .cancel()
        .await
        .unwrap();
}

async fn do_initialize(client: &mut impl Transport<rmcp::RoleClient>) {
    client.send(init_request()).await.unwrap();
    let _response = client.receive().await.unwrap();
}

// Server handles setLevel sent before initialized notification (processed by serve_inner).
#[tokio::test]
async fn server_init_set_level_response_is_empty_result() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let _server = tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    do_initialize(&mut client).await;
    client.send(set_level_request(2)).await.unwrap();

    // The handler may send logging notifications before the response;
    // skip notifications to find the EmptyResult response.
    let response = loop {
        let msg = client.receive().await.unwrap();
        if matches!(msg, ServerJsonRpcMessage::Response(_)) {
            break msg;
        }
    };
    assert!(
        matches!(
            response,
            ServerJsonRpcMessage::Response(ref r)
                if matches!(r.result, ServerResult::EmptyResult(_))
        ),
        "expected EmptyResult for setLevel, got: {response:?}"
    );
}

// Server initializes successfully when setLevel is sent before the initialized notification.
#[tokio::test]
async fn server_init_succeeds_after_set_level_before_initialized() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    do_initialize(&mut client).await;
    client.send(set_level_request(2)).await.unwrap();
    // Skip notifications until we get the response
    loop {
        let msg = client.receive().await.unwrap();
        if matches!(msg, ServerJsonRpcMessage::Response(_)) {
            break;
        }
    }
    client.send(initialized_notification()).await.unwrap();

    let result = server_handle.await.unwrap();
    assert!(
        result.is_ok(),
        "server should initialize successfully after setLevel"
    );
    result.unwrap().cancel().await.unwrap();
}

// Server responds with EmptyResult to ping received before initialize request.
#[tokio::test]
async fn server_init_ping_response_is_empty_result_before_initialize() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let _server = tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client.send(ping_request(1)).await.unwrap();

    let response = client.receive().await.unwrap();
    assert!(
        matches!(
            response,
            ServerJsonRpcMessage::Response(ref r)
                if matches!(r.result, ServerResult::EmptyResult(_))
        ),
        "expected EmptyResult for pre-initialize ping, got: {response:?}"
    );
}

// Server initializes successfully when ping is sent before the initialize request.
#[tokio::test]
async fn server_init_succeeds_after_ping_before_initialize() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client.send(ping_request(1)).await.unwrap();
    let _pong = client.receive().await.unwrap();
    do_initialize(&mut client).await;
    client.send(initialized_notification()).await.unwrap();

    let result = server_handle.await.unwrap();
    assert!(
        result.is_ok(),
        "server should initialize successfully after pre-initialize ping"
    );
    result.unwrap().cancel().await.unwrap();
}

// Server responds with EmptyResult to ping received before initialized.
#[tokio::test]
async fn server_init_ping_response_is_empty_result() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let _server = tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    do_initialize(&mut client).await;
    client.send(ping_request(2)).await.unwrap();

    let response = client.receive().await.unwrap();
    assert!(
        matches!(
            response,
            ServerJsonRpcMessage::Response(ref r)
                if matches!(r.result, ServerResult::EmptyResult(_))
        ),
        "expected EmptyResult for ping, got: {response:?}"
    );
}

// Server initializes successfully when ping is sent before the initialized notification.
#[tokio::test]
async fn server_init_succeeds_after_ping_before_initialized() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    do_initialize(&mut client).await;
    client.send(ping_request(2)).await.unwrap();
    let _response = client.receive().await.unwrap();
    client.send(initialized_notification()).await.unwrap();

    let result = server_handle.await.unwrap();
    assert!(
        result.is_ok(),
        "server should initialize successfully after ping"
    );
    result.unwrap().cancel().await.unwrap();
}

// Server buffers tools/list sent before initialized and processes it after initialization.
#[tokio::test]
async fn server_init_buffers_request_before_initialized() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    do_initialize(&mut client).await;
    // Send tools/list before initialized notification
    client.send(list_tools_request(2)).await.unwrap();
    // Now send initialized notification
    client.send(initialized_notification()).await.unwrap();

    // The buffered tools/list should be processed — expect a response
    let response = client.receive().await.unwrap();
    assert!(
        matches!(response, ServerJsonRpcMessage::Response(_)),
        "expected response for buffered tools/list, got: {response:?}"
    );

    let result = server_handle.await.unwrap();
    assert!(
        result.is_ok(),
        "server should initialize successfully when buffering pre-init messages"
    );
    result.unwrap().cancel().await.unwrap();
}

fn init_request_with_version(v: &str) -> ClientJsonRpcMessage {
    msg(&format!(
        r#"{{
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {{
                "protocolVersion": "{v}",
                "capabilities": {{}},
                "clientInfo": {{ "name": "test-client", "version": "0.0.1" }}
            }}
        }}"#
    ))
}

async fn negotiate_version<H>(handler: H, client_version: &str) -> ProtocolVersion
where
    H: ServerHandler + 'static,
{
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let _server = tokio::spawn(async move { handler.serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client
        .send(init_request_with_version(client_version))
        .await
        .unwrap();
    let response = client.receive().await.unwrap();
    let ServerJsonRpcMessage::Response(r) = response else {
        panic!("expected initialize response, got {response:?}");
    };
    let ServerResult::InitializeResult(init) = r.result else {
        panic!("expected InitializeResult");
    };
    init.protocol_version
}

#[tokio::test]
async fn server_echoes_client_protocol_version_when_known_old() {
    let negotiated = negotiate_version(TestServer::new(), "2024-11-05").await;
    assert_eq!(negotiated, ProtocolVersion::V_2024_11_05);
}

// `initialize` can only answer with a version that still has a handshake, so a
// client naming `LATEST` gets `LATEST_WITH_INITIALIZE` instead.
#[tokio::test]
async fn server_falls_back_to_newest_handshake_version_when_client_requests_latest() {
    let negotiated = negotiate_version(TestServer::new(), ProtocolVersion::LATEST.as_str()).await;
    assert_eq!(negotiated, ProtocolVersion::LATEST_WITH_INITIALIZE);
}

#[tokio::test]
async fn server_falls_back_when_client_protocol_version_unknown() {
    let negotiated = negotiate_version(TestServer::new(), "2099-99-99").await;
    assert_eq!(negotiated, ProtocolVersion::LATEST_WITH_INITIALIZE);
}

struct PinnedServer;

impl ServerHandler for PinnedServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().build())
            .with_protocol_version(ProtocolVersion::V_2025_06_18)
    }
}

#[tokio::test]
async fn server_pinned_version_does_not_override_known_client_request() {
    let negotiated = negotiate_version(
        PinnedServer,
        ProtocolVersion::LATEST_WITH_INITIALIZE.as_str(),
    )
    .await;
    assert_eq!(negotiated, ProtocolVersion::LATEST_WITH_INITIALIZE);
}

#[tokio::test]
async fn server_pinned_version_used_as_fallback_when_client_requests_latest() {
    let negotiated = negotiate_version(PinnedServer, ProtocolVersion::LATEST.as_str()).await;
    assert_eq!(negotiated, ProtocolVersion::V_2025_06_18);
}

#[tokio::test]
async fn server_pinned_version_used_as_fallback_for_unknown_client_request() {
    let negotiated = negotiate_version(PinnedServer, "2099-99-99").await;
    assert_eq!(negotiated, ProtocolVersion::V_2025_06_18);
}

fn duplicate_init_request(id: u64, version: &str) -> ClientJsonRpcMessage {
    msg(&format!(
        r#"{{
            "jsonrpc": "2.0",
            "id": {id},
            "method": "initialize",
            "params": {{
                "protocolVersion": "{version}",
                "capabilities": {{ "sampling": {{}} }},
                "clientInfo": {{ "name": "renegotiated-client", "version": "9.9.9" }}
            }}
        }}"#
    ))
}

#[tokio::test]
async fn server_accepts_duplicate_initialize() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let _server = tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    do_initialize(&mut client).await;
    client.send(initialized_notification()).await.unwrap();

    client
        .send(duplicate_init_request(2, "2025-11-25"))
        .await
        .unwrap();
    let response = client.receive().await.unwrap();
    assert!(
        matches!(response, ServerJsonRpcMessage::Response(_)),
        "expected successful InitializeResult, got: {response:?}"
    );
}

#[tokio::test]
async fn server_session_remains_usable_after_renegotiation() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let _server = tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    do_initialize(&mut client).await;
    client.send(initialized_notification()).await.unwrap();
    client
        .send(duplicate_init_request(2, "2025-11-25"))
        .await
        .unwrap();
    let _renegotiated = client.receive().await.unwrap();

    client.send(ping_request(3)).await.unwrap();
    let pong = client.receive().await.unwrap();
    assert!(
        matches!(
            pong,
            ServerJsonRpcMessage::Response(ref r)
                if matches!(r.result, ServerResult::EmptyResult(_))
        ),
        "expected EmptyResult ping after renegotiation, got: {pong:?}"
    );
}

// Server buffers multiple requests before initialized and processes them in order.
#[tokio::test]
async fn server_init_buffers_multiple_requests_before_initialized() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    do_initialize(&mut client).await;
    // Send two requests before initialized
    client.send(list_tools_request(2)).await.unwrap();
    client.send(ping_request(3)).await.unwrap();
    // Now send initialized notification
    client.send(initialized_notification()).await.unwrap();

    // Both buffered messages should get responses
    let response1 = client.receive().await.unwrap();
    let response2 = client.receive().await.unwrap();
    assert!(
        matches!(response1, ServerJsonRpcMessage::Response(_)),
        "expected response for first buffered message, got: {response1:?}"
    );
    assert!(
        matches!(response2, ServerJsonRpcMessage::Response(_)),
        "expected response for second buffered message, got: {response2:?}"
    );

    let result = server_handle.await.unwrap();
    assert!(
        result.is_ok(),
        "server should initialize successfully with multiple buffered messages"
    );
    result.unwrap().cancel().await.unwrap();
}

#[tokio::test]
async fn pre_init_cancelled_notification_is_ignored_and_server_continues() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle =
        tokio::spawn(async move { TestServer::new().serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    // 1) Cancellation before any request (unknown request id) must be ignored.
    client
        .send(msg(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}"#,
        ))
        .await
        .unwrap();

    // 2) server/discover followed by cancellation of that discover request must also be ignored.
    client
        .send(discover_request(1, "2026-07-28", true))
        .await
        .unwrap();
    let discover_resp = client.receive().await.unwrap();
    assert!(
        matches!(discover_resp, ServerJsonRpcMessage::Response(_)),
        "expected discover response, got: {discover_resp:?}"
    );
    client
        .send(msg(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        ))
        .await
        .unwrap();

    // Subsequent standard initialize must still succeed cleanly.
    client
        .send(msg(r#"{
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0.0.1" }
            }
        }"#))
        .await
        .unwrap();
    let init_resp = client.receive().await.unwrap();
    assert!(
        matches!(
            init_resp,
            ServerJsonRpcMessage::Response(ref r)
                if matches!(r.result, ServerResult::InitializeResult(_))
        ),
        "expected InitializeResult after pre-init cancellations, got: {init_resp:?}"
    );
    client.send(initialized_notification()).await.unwrap();

    let service = server_handle
        .await
        .unwrap()
        .expect("server should remain running and complete initialization");
    service.cancel().await.unwrap();
}

const STARTUP_DEADLINE: Duration = Duration::from_millis(50);

/// Never selects a lifecycle: answers every pong with another ping until the
/// server hangs up.
async fn ping_until_disconnected(mut client: impl Transport<rmcp::RoleClient>) {
    for id in 0.. {
        if client.send(ping_request(id)).await.is_err() || client.receive().await.is_none() {
            return;
        }
    }
}

#[tokio::test]
async fn startup_deadline_elapses_while_client_only_pings() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);
    tokio::spawn(ping_until_disconnected(client));

    let startup =
        tokio::time::timeout(STARTUP_DEADLINE, TestServer::new().serve(server_transport)).await;

    assert!(
        startup.is_err(),
        "a client that only pings must not outlast the startup deadline"
    );
}

#[tokio::test]
async fn abandoning_startup_disconnects_client() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);
    let pinger = tokio::spawn(ping_until_disconnected(client));

    let _elapsed =
        tokio::time::timeout(STARTUP_DEADLINE, TestServer::new().serve(server_transport)).await;

    let disconnected = tokio::time::timeout(Duration::from_secs(5), pinger).await;
    assert!(
        disconnected.is_ok(),
        "the client should see the transport close once startup is abandoned"
    );
}

#[tokio::test]
async fn cancelling_startup_token_ends_bootstrap_after_pre_init_ping() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let ct = CancellationToken::new();
    let startup = tokio::spawn(TestServer::new().serve_with_ct(server_transport, ct.clone()));
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);
    client.send(ping_request(1)).await.unwrap();
    let _pong = client.receive().await.unwrap();

    ct.cancel();

    assert!(matches!(
        startup.await.unwrap(),
        Err(ServerInitializeError::Cancelled)
    ));
}

struct PeerUsingInitializeServer {
    notifications: usize,
}

impl ServerHandler for PeerUsingInitializeServer {
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, ErrorData> {
        for _ in 0..self.notifications {
            let notified = context.peer.notify_tool_list_changed().await;
            assert!(
                notified.is_ok(),
                "notification during initialize failed: {notified:?}"
            );
        }
        let ping = context
            .peer
            .send_request(rmcp::model::ServerRequest::PingRequest(Default::default()))
            .await;
        assert!(
            matches!(
                &ping,
                Err(rmcp::ServiceError::McpError(error))
                    if error.code == rmcp::model::ErrorCode::INVALID_REQUEST
            ),
            "a request before the initialize response cannot get an answer: {ping:?}"
        );
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }
}

#[tokio::test]
async fn initialize_handler_using_its_peer_does_not_hang() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    // A backlog larger than the peer channel's capacity must all arrive.
    let notifications = 1100;
    let server = tokio::spawn(async move {
        PeerUsingInitializeServer { notifications }
            .serve(server_transport)
            .await
    });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client.send(init_request()).await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), expect_response(&mut client))
        .await
        .expect("initialize handler hung on its peer");
    assert!(matches!(response, ServerResult::InitializeResult(_)));
    for received in 0..notifications {
        let notification = tokio::time::timeout(Duration::from_secs(5), client.receive())
            .await
            .unwrap_or_else(|_| panic!("only {received} of {notifications} notifications arrived"));
        assert!(matches!(
            notification,
            Some(ServerJsonRpcMessage::Notification(_))
        ));
    }
    server.await.unwrap().unwrap().cancel().await.unwrap();
}

#[tokio::test]
async fn queued_notifications_do_not_block_a_client_that_writes_before_reading() {
    let (server_transport, client_transport) = tokio::io::duplex(16);
    let notifications = 3;
    let server = tokio::spawn(async move {
        PeerUsingInitializeServer { notifications }
            .serve(server_transport)
            .await
    });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    let handshake = async {
        client.send(init_request()).await.unwrap();
        let response = expect_response(&mut client).await;
        assert!(matches!(response, ServerResult::InitializeResult(_)));
        client.send(initialized_notification()).await.unwrap();
        for _ in 0..notifications {
            assert!(matches!(
                client.receive().await,
                Some(ServerJsonRpcMessage::Notification(_))
            ));
        }
    };
    tokio::time::timeout(Duration::from_secs(5), handshake)
        .await
        .expect("server stopped reading while writing queued notifications");
    server.await.unwrap().unwrap().cancel().await.unwrap();
}

#[tokio::test]
async fn input_ending_while_queued_notifications_are_written_closes_the_session() {
    use futures::StreamExt;

    let (output_tx, mut output_rx) = futures::channel::mpsc::channel::<ServerJsonRpcMessage>(1);
    let (input_ended_tx, input_ended_rx) = tokio::sync::oneshot::channel();
    let input = futures::stream::unfold(
        (Some(init_request()), Some(input_ended_tx)),
        |(request, input_ended)| async move {
            match request {
                Some(request) => Some((request, (None, input_ended))),
                None => {
                    if let Some(input_ended) = input_ended {
                        let _ = input_ended.send(());
                    }
                    None
                }
            }
        },
    );
    let notifications = 3;
    let server = tokio::spawn(async move {
        PeerUsingInitializeServer { notifications }
            .serve((output_tx, Box::pin(input)))
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), input_ended_rx)
        .await
        .expect("server did not read its input while writing queued notifications")
        .unwrap();
    for _ in 0..=notifications {
        assert!(output_rx.next().await.is_some());
    }
    let quit_reason = tokio::time::timeout(
        Duration::from_secs(10),
        server.await.unwrap().unwrap().waiting(),
    )
    .await
    .expect("session did not end after its input ended");
    assert!(
        matches!(quit_reason, Ok(rmcp::service::QuitReason::Closed)),
        "{quit_reason:?}"
    );
}

const SEQUENCE_METHOD: &str = "notifications/test/sequence";
const SEQUENCE_LENGTH: u64 = 40;

struct BackgroundSequenceServer;

impl ServerHandler for BackgroundSequenceServer {
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, ErrorData> {
        let peer = context.peer.clone();
        tokio::spawn(async move {
            for number in 0..SEQUENCE_LENGTH {
                let notification = rmcp::model::CustomNotification::new(
                    SEQUENCE_METHOD,
                    Some(serde_json::json!({ "number": number })),
                );
                if peer
                    .send_notification(rmcp::model::ServerNotification::CustomNotification(
                        notification,
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        // Return while the task is partway through its sequence.
        tokio::time::sleep(Duration::from_millis(20)).await;
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notifications_from_a_task_spawned_in_initialize_stay_in_order() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server =
        tokio::spawn(async move { BackgroundSequenceServer.serve(server_transport).await });
    let mut client = IntoTransport::<rmcp::RoleClient, _, _>::into_transport(client_transport);

    client.send(init_request()).await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), expect_response(&mut client))
        .await
        .expect("initialize handler hung");
    assert!(matches!(response, ServerResult::InitializeResult(_)));

    let mut received = Vec::new();
    while received.len() < SEQUENCE_LENGTH as usize {
        let message = tokio::time::timeout(Duration::from_secs(5), client.receive())
            .await
            .unwrap_or_else(|_| panic!("sequence stopped after {received:?}"));
        let Some(ServerJsonRpcMessage::Notification(message)) = message else {
            panic!("expected a notification, got {message:?}");
        };
        let rmcp::model::ServerNotification::CustomNotification(notification) =
            message.notification
        else {
            panic!("expected a sequence notification");
        };
        assert_eq!(notification.method, SEQUENCE_METHOD);
        received.push(notification.params.unwrap()["number"].as_u64().unwrap());
    }
    assert_eq!(received, (0..SEQUENCE_LENGTH).collect::<Vec<_>>());
    server.await.unwrap().unwrap().cancel().await.unwrap();
}

#[cfg(all(
    feature = "transport-streamable-http-server",
    feature = "transport-streamable-http-client-reqwest"
))]
struct ToolListWatcher(tokio::sync::mpsc::UnboundedSender<()>);

#[cfg(all(
    feature = "transport-streamable-http-server",
    feature = "transport-streamable-http-client-reqwest"
))]
impl rmcp::ClientHandler for ToolListWatcher {
    async fn on_tool_list_changed(&self, _: rmcp::service::NotificationContext<rmcp::RoleClient>) {
        let _ = self.0.send(());
    }

    fn get_info(&self) -> rmcp::model::ClientConfig {
        rmcp::model::ClientConfig::default()
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }
}

#[cfg(all(
    feature = "transport-streamable-http-server",
    feature = "transport-streamable-http-client-reqwest"
))]
#[tokio::test]
async fn initialize_handler_using_its_peer_completes_an_http_session() {
    use rmcp::transport::{
        StreamableHttpClientTransport,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    };

    let service: StreamableHttpService<PeerUsingInitializeServer, LocalSessionManager> =
        StreamableHttpService::new(
            || Ok(PeerUsingInitializeServer { notifications: 1 }),
            Default::default(),
            StreamableHttpServerConfig::default().with_sse_keep_alive(None),
        );
    let router = axum::Router::new().route_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    let (tool_list_changed, mut tool_list_changes) = tokio::sync::mpsc::unbounded_channel();
    let client = tokio::time::timeout(
        Duration::from_secs(5),
        ToolListWatcher(tool_list_changed).serve(StreamableHttpClientTransport::from_uri(format!(
            "http://{address}/mcp"
        ))),
    )
    .await
    .expect("initialize handler hung on its peer")
    .expect("initialize over a streamable HTTP session failed");
    tokio::time::timeout(Duration::from_secs(5), tool_list_changes.recv())
        .await
        .expect("notification sent during initialize never arrived");
    client.cancel().await.unwrap();
    server.abort();
}
