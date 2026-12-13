// cargo test --features "server client" --package rmcp test_client_initialization
#![cfg(all(feature = "client", not(feature = "local")))]

mod common;

use std::borrow::Cow;

use common::handlers::TestClientHandler;
use rmcp::{
    ErrorData as McpError, RoleClient, Service, ServiceExt,
    model::{
        ClientConfig, ClientJsonRpcMessage, ClientNotification, ClientResult, ErrorCode, ErrorData,
        InitializeRequestParams, InitializeResult, JsonRpcError, JsonRpcVersion2_0, PingRequest,
        ProtocolVersion, RequestId, ServerCapabilities, ServerJsonRpcMessage, ServerNotification,
        ServerRequest, ServerResult,
    },
    service::{ClientInitializeError, NotificationContext, RequestContext},
    transport::{IntoTransport, Transport},
};

fn stringify_numeric_id(id: RequestId) -> RequestId {
    let RequestId::Number(id) = id else {
        panic!("expected a numeric request ID");
    };
    RequestId::String(id.to_string().into())
}

#[tokio::test]
async fn client_initialization_accepts_stringified_numeric_response_id() {
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(request) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default()),
                ),
                stringify_numeric_id(request.id),
            ))
            .await
            .expect("send initialize response");
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Notification(_))
        ));
    });

    let client = TestClientHandler::new(true, true)
        .serve(client_transport)
        .await
        .expect("client should accept stringified initialize response ID");
    assert!(
        client
            .peer_info()
            .expect("peer info should be retained")
            .server_info
            .is_some(),
        "initialize always provides a server implementation identity"
    );
    client.cancel().await.expect("cancel client");
    server_task.await.expect("server task");
}

#[tokio::test]
async fn client_correlates_stringified_numeric_response_id() {
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(initialize) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default()),
                ),
                initialize.id,
            ))
            .await
            .expect("send initialize response");
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Notification(_))
        ));

        let ClientJsonRpcMessage::Request(request) =
            server.receive().await.expect("expected tools/list request")
        else {
            panic!("expected tools/list request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::ListToolsResult(Default::default()),
                stringify_numeric_id(request.id),
            ))
            .await
            .expect("send tools/list response");
    });

    let client = TestClientHandler::new(true, true)
        .serve(client_transport)
        .await
        .expect("initialize client");
    client
        .list_tools(None)
        .await
        .expect("client should correlate stringified response ID");
    client.cancel().await.expect("cancel client");
    server_task.await.expect("server task");
}

#[tokio::test]
async fn test_client_init_handles_jsonrpc_error() {
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);

    let client_handle = tokio::spawn(async move {
        TestClientHandler::new(true, true)
            .serve(client_transport)
            .await
    });

    tokio::spawn(async move {
        let request = server.receive().await;
        // Echo the request's own id back on the error so it correlates: an
        // uncorrelated id would surface as `UncorrelatedErrorResponse`
        // instead of the `JsonRpcError` this test exercises.
        let request_id = request
            .and_then(|message| message.into_request())
            .map(|(_, id)| id)
            .expect("client sent an initialize request");

        let error_msg = ServerJsonRpcMessage::Error(JsonRpcError {
            jsonrpc: JsonRpcVersion2_0,
            id: Some(request_id),
            error: ErrorData {
                code: ErrorCode(-32600),
                message: Cow::Borrowed("Invalid Request"),
                data: None,
            },
        });
        let _: Result<(), _> = server.send(error_msg).await;
    });

    let result = client_handle.await.unwrap();

    assert!(result.is_err());
    match result {
        Err(rmcp::service::ClientInitializeError::JsonRpcError(error_data)) => {
            assert_eq!(error_data.code, ErrorCode(-32600));
            assert_eq!(error_data.message, "Invalid Request");
        }
        _ => panic!("Expected ClientInitializeError::JsonRpcError"),
    }
}

#[tokio::test]
async fn client_answers_server_ping_during_initialize() {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(initialize) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        let ping_id = RequestId::String("server-ping".into());
        server
            .send(ServerJsonRpcMessage::request(
                ServerRequest::PingRequest(PingRequest::default()),
                ping_id.clone(),
            ))
            .await
            .expect("send ping");
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default())
                        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE),
                ),
                initialize.id,
            ))
            .await
            .expect("send initialize response");

        let Some(ClientJsonRpcMessage::Response(response)) = server.receive().await else {
            panic!("expected the ping response before notifications/initialized");
        };
        assert_eq!(response.id, ping_id);
        assert!(matches!(response.result, ClientResult::EmptyResult(_)));
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Notification(notification))
                if matches!(notification.notification, ClientNotification::InitializedNotification(_))
        ));
    });

    let client = ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(client_transport)
        .await
        .expect("initialize client");
    client.cancel().await.expect("cancel client");
    server_task.await.expect("server task");
}

fn custom_protocol_version(version: &str) -> ProtocolVersion {
    serde_json::from_value(serde_json::Value::String(version.to_string()))
        .expect("deserialize custom protocol version")
}

#[tokio::test]
async fn client_rejects_unsupported_future_protocol_version() {
    let unsupported = custom_protocol_version("2099-01-01");
    let server_version = unsupported.clone();
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(initialize) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default())
                        .with_protocol_version(server_version),
                ),
                initialize.id,
            ))
            .await
            .expect("send initialize response");
        assert!(
            server.receive().await.is_none(),
            "client must disconnect without sending notifications/initialized"
        );
    });

    let err = ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(client_transport)
        .await
        .expect_err("client must reject unsupported future protocol version");
    match err {
        ClientInitializeError::NoCompatibleProtocolVersion {
            client_supported,
            server_supported,
        } => {
            assert_eq!(client_supported, ProtocolVersion::KNOWN_VERSIONS);
            assert_eq!(server_supported, vec![unsupported]);
        }
        other => panic!("expected NoCompatibleProtocolVersion, got {other:?}"),
    }
    server_task.await.expect("server task");
}

#[tokio::test]
async fn client_rejects_unsupported_older_protocol_version() {
    let unsupported = custom_protocol_version("1999-01-01");
    let server_version = unsupported.clone();
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(initialize) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default())
                        .with_protocol_version(server_version),
                ),
                initialize.id,
            ))
            .await
            .expect("send initialize response");
        assert!(
            server.receive().await.is_none(),
            "client must disconnect without sending notifications/initialized"
        );
    });

    let err = ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(client_transport)
        .await
        .expect_err("client must reject unsupported older protocol version");
    match err {
        ClientInitializeError::NoCompatibleProtocolVersion {
            client_supported,
            server_supported,
        } => {
            assert_eq!(client_supported, ProtocolVersion::KNOWN_VERSIONS);
            assert_eq!(server_supported, vec![unsupported]);
        }
        other => panic!("expected NoCompatibleProtocolVersion, got {other:?}"),
    }
    server_task.await.expect("server task");
}

#[tokio::test]
async fn client_accepts_older_known_protocol_version() {
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(initialize) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default())
                        .with_protocol_version(ProtocolVersion::V_2024_11_05),
                ),
                initialize.id,
            ))
            .await
            .expect("send initialize response");
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Notification(notification))
                if matches!(notification.notification, ClientNotification::InitializedNotification(_))
        ));
    });

    let client = ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(client_transport)
        .await
        .expect("client should accept older known protocol version");
    assert_eq!(
        client.peer_info().expect("peer info").protocol_version,
        ProtocolVersion::V_2024_11_05
    );
    client.cancel().await.expect("cancel client");
    server_task.await.expect("server task");
}

#[tokio::test]
async fn client_accepts_pinned_custom_protocol_version_when_echoed() {
    let pinned = custom_protocol_version("2027-01-01");
    let server_version = pinned.clone();
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(initialize) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default())
                        .with_protocol_version(server_version),
                ),
                initialize.id,
            ))
            .await
            .expect("send initialize response");
        assert!(matches!(
            server.receive().await,
            Some(ClientJsonRpcMessage::Notification(notification))
                if matches!(notification.notification, ClientNotification::InitializedNotification(_))
        ));
    });

    let client = ClientConfig::default()
        .with_protocol_version(pinned.clone())
        .serve(client_transport)
        .await
        .expect("client pinned to a custom version should connect when server echoes it");
    assert_eq!(
        client.peer_info().expect("peer info").protocol_version,
        pinned
    );
    client.cancel().await.expect("cancel client");
    server_task.await.expect("server task");
}

#[tokio::test]
async fn client_rejects_unsupported_version_when_pinned_to_custom_version() {
    let pinned = custom_protocol_version("2027-01-01");
    let unsupported = custom_protocol_version("2099-01-01");
    let server_version = unsupported.clone();
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(initialize) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default())
                        .with_protocol_version(server_version),
                ),
                initialize.id,
            ))
            .await
            .expect("send initialize response");
        assert!(
            server.receive().await.is_none(),
            "client must disconnect without sending notifications/initialized"
        );
    });

    let err = ClientConfig::default()
        .with_protocol_version(pinned.clone())
        .serve(client_transport)
        .await
        .expect_err("client must reject a version neither requested nor supported");
    match err {
        ClientInitializeError::NoCompatibleProtocolVersion {
            client_supported,
            server_supported,
        } => {
            assert!(client_supported.contains(&pinned));
            assert_eq!(server_supported, vec![unsupported]);
        }
        other => panic!("expected NoCompatibleProtocolVersion, got {other:?}"),
    }
    server_task.await.expect("server task");
}

#[derive(Debug)]
struct RestrictedVersionClient;

impl Service<RoleClient> for RestrictedVersionClient {
    async fn handle_request(
        &self,
        _request: ServerRequest,
        _context: RequestContext<RoleClient>,
    ) -> Result<ClientResult, McpError> {
        Err(McpError::internal_error("unexpected request", None))
    }

    async fn handle_notification(
        &self,
        _notification: ServerNotification,
        _context: NotificationContext<RoleClient>,
    ) -> Result<(), McpError> {
        Ok(())
    }

    fn get_info(&self) -> InitializeRequestParams {
        ClientConfig::default().with_protocol_version(ProtocolVersion::V_2025_11_25)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[ProtocolVersion::V_2025_11_25])
    }
}

#[tokio::test]
async fn client_respects_custom_supported_protocol_versions() {
    let (server_transport, client_transport) = tokio::io::duplex(1024);
    let mut server = IntoTransport::<rmcp::RoleServer, _, _>::into_transport(server_transport);
    let server_task = tokio::spawn(async move {
        let ClientJsonRpcMessage::Request(initialize) =
            server.receive().await.expect("expected initialize request")
        else {
            panic!("expected initialize request");
        };
        server
            .send(ServerJsonRpcMessage::response(
                ServerResult::InitializeResult(
                    InitializeResult::new(ServerCapabilities::default())
                        .with_protocol_version(ProtocolVersion::V_2024_11_05),
                ),
                initialize.id,
            ))
            .await
            .expect("send initialize response");
        assert!(
            server.receive().await.is_none(),
            "client must disconnect without sending notifications/initialized"
        );
    });

    let err = RestrictedVersionClient
        .serve(client_transport)
        .await
        .expect_err("client must reject version excluded by supported_protocol_versions");
    match err {
        ClientInitializeError::NoCompatibleProtocolVersion {
            client_supported,
            server_supported,
        } => {
            assert_eq!(client_supported, vec![ProtocolVersion::V_2025_11_25]);
            assert_eq!(server_supported, vec![ProtocolVersion::V_2024_11_05]);
        }
        other => panic!("expected NoCompatibleProtocolVersion, got {other:?}"),
    }
    server_task.await.expect("server task");
}
