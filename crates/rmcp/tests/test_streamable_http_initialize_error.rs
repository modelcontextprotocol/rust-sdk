#![cfg(all(
    feature = "client",
    feature = "transport-streamable-http-client",
    feature = "transport-streamable-http-client-reqwest",
    not(feature = "local")
))]

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, Response},
    routing::post,
};
use futures::{StreamExt, stream};
use rmcp::{
    ClientServiceExt, ServiceError, ServiceExt,
    model::{ClientConfig, ProtocolVersion},
    service::{ClientInitializeError, ClientLifecycleMode},
    transport::{
        StreamableHttpClientTransport,
        common::client_side_sse::{FixedInterval, NeverRetry},
        streamable_http_client::{StreamableHttpClientTransportConfig, StreamableHttpError},
    },
};
use serde_json::{Value, json};

fn initialize_error(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32602,
            "message": "Unsupported protocol version",
            "data": { "supported": ["2024-11-05"], "requested": "1.0.0" }
        }
    })
}

/// A single SSE event, optionally followed by a stream that never ends.
fn sse_response(message: Value, hold_open: bool) -> Response<Body> {
    let event = format!("data: {message}\n\n");
    let body = if hold_open {
        let first = stream::once(async move { Ok::<_, std::io::Error>(event) });
        Body::from_stream(first.chain(stream::pending()))
    } else {
        Body::from(event)
    };
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(body)
        .unwrap()
}

fn json_response(message: Value, session_id: Option<&str>) -> Response<Body> {
    let mut builder = Response::builder()
        .status(200)
        .header("content-type", "application/json");
    if let Some(session_id) = session_id {
        builder = builder.header("mcp-session-id", session_id);
    }
    builder.body(Body::from(message.to_string())).unwrap()
}

async fn spawn(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}/mcp")
}

async fn spawn_sse_initialize_error_server(hold_open: bool) -> String {
    let router = Router::new().route(
        "/mcp",
        post(move |body: Bytes| async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            sse_response(initialize_error(request["id"].clone()), hold_open)
        }),
    );
    spawn(router).await
}

async fn assert_initialize_jsonrpc_error(uri: String) {
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        ().serve(StreamableHttpClientTransport::from_uri(uri)),
    )
    .await
    .expect("serve() should not hang on an initialize error");
    match result {
        Err(ClientInitializeError::JsonRpcError(error)) => {
            assert_eq!(error.code.0, -32602);
            assert_eq!(error.message, "Unsupported protocol version");
            assert_eq!(
                error.data,
                Some(json!({ "supported": ["2024-11-05"], "requested": "1.0.0" }))
            );
        }
        other => panic!("expected ClientInitializeError::JsonRpcError, got: {other:?}"),
    }
}

#[tokio::test]
async fn initialize_sse_error_then_stream_end_returns_jsonrpc_error() {
    let uri = spawn_sse_initialize_error_server(false).await;
    assert_initialize_jsonrpc_error(uri).await;
}

#[tokio::test]
async fn initialize_sse_error_with_stream_held_open_returns_jsonrpc_error() {
    let uri = spawn_sse_initialize_error_server(true).await;
    assert_initialize_jsonrpc_error(uri).await;
}

type RequestLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

fn initialize_result(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id,
        "result": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "serverInfo": {"name": "mock", "version": "1"}
        }
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Handshake {
    Stateless,
    Session,
    Fallback,
    Recovery,
}

async fn spawn_interrupted_initialize(
    handshake: Handshake,
    session: Option<&'static str>,
    log: RequestLog,
) -> String {
    let requests = log.clone();
    let pending = Arc::new(Mutex::new(None));
    let resume = pending.clone();
    let gets = log;
    let router = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, body: Bytes| {
            let requests = requests.clone();
            let pending = pending.clone();
            async move {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let method = request["method"].as_str().unwrap();
                let id = request["id"].clone();
                let sid = headers
                    .get("mcp-session-id")
                    .map(|v| v.to_str().unwrap().to_owned());
                let mut log = requests.lock().unwrap();
                let first = log.is_empty();
                log.push((method.to_owned(), sid.clone()));
                match method {
                    "server/discover" => json_response(
                        json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": {"code": -32601, "message": "Method not found"}
                        }),
                        None,
                    ),
                    "initialize" if handshake == Handshake::Recovery && first => {
                        json_response(initialize_result(id), Some("old"))
                    }
                    "initialize" => {
                        *pending.lock().unwrap() = Some((id, tokio::time::Instant::now()));
                        let mut response =
                            Response::builder().header("content-type", "text/event-stream");
                        if let Some(session) = session {
                            response = response.header("mcp-session-id", session);
                        }
                        response
                            .body(Body::from("id: 17\nretry: 20\ndata:\n\n"))
                            .unwrap()
                    }
                    "notifications/initialized" => {
                        Response::builder().status(202).body(Body::empty()).unwrap()
                    }
                    "tools/list" if sid.as_deref() == Some("old") => {
                        Response::builder().status(404).body(Body::empty()).unwrap()
                    }
                    "tools/list" => json_response(
                        json!({"jsonrpc":"2.0", "id":id, "result":{"tools":[]}}),
                        None,
                    ),
                    _ => panic!("unexpected POST {method}"),
                }
            }
        })
        .get(move |headers: HeaderMap| {
            let resume = resume.clone();
            let gets = gets.clone();
            async move {
                // A session can also open a standalone listener after startup.
                let Some(cursor) = headers.get("last-event-id") else {
                    return Response::builder().status(405).body(Body::empty()).unwrap();
                };
                let sid = headers
                    .get("mcp-session-id")
                    .map(|v| v.to_str().unwrap().to_owned());
                gets.lock()
                    .unwrap()
                    .push((format!("GET {}", cursor.to_str().unwrap()), sid));
                assert_eq!(headers["authorization"], "Bearer test");
                assert_eq!(headers["x-test"], "custom");
                let (id, start) = resume.lock().unwrap().take().unwrap();
                assert!(start.elapsed() >= Duration::from_millis(20));
                sse_response(initialize_result(id), true)
            }
        }),
    );
    spawn(router).await
}

#[rstest::rstest]
#[case::stateless(Handshake::Stateless)]
#[case::session(Handshake::Session)]
#[case::discover_fallback(Handshake::Fallback)]
#[case::session_recovery(Handshake::Recovery)]
#[tokio::test]
async fn initialize_resumes_without_reposting(#[case] handshake: Handshake) {
    let session = (handshake != Handshake::Stateless).then_some("new");
    let log = RequestLog::default();
    let uri = spawn_interrupted_initialize(handshake, session, log.clone()).await;
    let mut config = StreamableHttpClientTransportConfig::with_uri(uri).auth_header("test");
    config.custom_headers.insert(
        http::HeaderName::from_static("x-test"),
        "custom".parse().unwrap(),
    );
    // The server's 20 ms retry must override a delay longer than the test timeout.
    let mut policy = FixedInterval::default();
    policy.duration = Duration::from_secs(60);
    config.retry_config = Arc::new(policy);
    let mode = if handshake == Handshake::Fallback {
        ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        }
    } else {
        ClientLifecycleMode::Initialize
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        let client = ClientConfig::default()
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .serve_with_lifecycle(StreamableHttpClientTransport::from_config(config), mode)
            .await
            .unwrap();
        client.list_tools(None).await.unwrap();
        client.cancel().await.unwrap();
    })
    .await
    .expect("initialize must finish without waiting for SSE EOF");

    let mut expected = Vec::new();
    if handshake == Handshake::Fallback {
        expected.push(("server/discover".into(), None));
    }
    if handshake == Handshake::Recovery {
        expected.extend([
            ("initialize".into(), None),
            ("notifications/initialized".into(), Some("old".into())),
            ("tools/list".into(), Some("old".into())),
        ]);
    }
    expected.extend([
        ("initialize".into(), None),
        ("GET 17".into(), session.map(str::to_owned)),
        (
            "notifications/initialized".into(),
            session.map(str::to_owned),
        ),
        ("tools/list".into(), session.map(str::to_owned)),
    ]);
    assert_eq!(*log.lock().unwrap(), expected);
}

#[rstest::rstest]
#[case::no_cursor("retry: 1\ndata:\n\n", true)]
#[case::reset("id: 17\nretry: 1\ndata:\n\nid:\ndata:\n\n", true)]
#[case::disabled("id: 17\nretry: 1\ndata:\n\n", false)]
#[case::invalid_json("id: 17\nretry: 1\ndata: invalid\n\n", true)]
#[tokio::test]
async fn failed_initialize_does_not_retry(#[case] body: &'static str, #[case] retry: bool) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let calls = log.clone();
    let router = Router::new().route(
        "/mcp",
        axum::routing::any(move |method: http::Method| {
            calls.lock().unwrap().push(method);
            async move {
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(body))
                    .unwrap()
            }
        }),
    );
    let mut config = StreamableHttpClientTransportConfig::with_uri(spawn(router).await);
    if !retry {
        config.retry_config = Arc::new(NeverRetry::default());
    }
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        ClientConfig::default()
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .serve(StreamableHttpClientTransport::from_config(config)),
    )
    .await
    .expect("non-resumable initialization must fail promptly");
    assert!(matches!(
        result,
        Err(ClientInitializeError::ConnectionClosed(_))
    ));
    assert_eq!(*log.lock().unwrap(), [http::Method::POST]);
}

fn interrupted_initialize() -> Response<Body> {
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from("id: 17\nretry: 1\ndata:\n\n"))
        .unwrap()
}

#[rstest::rstest]
#[case::startup(false)]
#[case::discovery_fallback(true)]
#[tokio::test]
async fn initialize_resume_has_one_deadline(#[case] fallback: bool) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let posts = log.clone();
    let gets = log.clone();
    let router = Router::new().route(
        "/mcp",
        post(move |body: Bytes| {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let method = request["method"].as_str().unwrap();
            posts.lock().unwrap().push(method.to_owned());
            async move {
                if request["method"] == "server/discover" {
                    return json_response(
                        json!({"jsonrpc":"2.0","id": request["id"],
                        "error":{"code":-32601,"message":"Method not found"}}),
                        None,
                    );
                }
                interrupted_initialize()
            }
        })
        .get(move |headers: HeaderMap| {
            assert_eq!(headers["last-event-id"], "17");
            gets.lock().unwrap().push("GET".into());
            async move {
                if fallback {
                    // A second interruption must not reset the budget.
                    return interrupted_initialize();
                }
                // A standalone stream can stay open without ever answering initialize.
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(stream::pending::<
                        Result<Bytes, std::io::Error>,
                    >()))
                    .unwrap()
            }
        }),
    );
    let config = StreamableHttpClientTransportConfig::with_uri(spawn(router).await)
        .session_recovery_timeout(Duration::from_millis(250));
    let mode = if fallback {
        ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        }
    } else {
        ClientLifecycleMode::Initialize
    };
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        ClientConfig::default()
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .serve_with_lifecycle(StreamableHttpClientTransport::from_config(config), mode),
    )
    .await
    .expect("the recovery budget must bound initialize");
    assert!(result.is_err());
    let log = log.lock().unwrap();
    assert_eq!(log.iter().filter(|s| *s == "initialize").count(), 1);
    assert!(log.iter().any(|s| s == "GET"));
    assert!(!log.iter().any(|s| s == "notifications/initialized"));
}

#[tokio::test]
async fn uninterrupted_initialize_does_not_use_the_recovery_budget() {
    let router = Router::new().route(
        "/mcp",
        post(|body: Bytes| async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            if request["method"] == "initialize" {
                let response = initialize_result(request["id"].clone());
                let events = stream::once(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok::<_, std::io::Error>(format!("data: {response}\n\n"))
                });
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(events))
                    .unwrap()
            } else {
                Response::builder().status(202).body(Body::empty()).unwrap()
            }
        }),
    );
    let config = StreamableHttpClientTransportConfig::with_uri(spawn(router).await)
        .session_recovery_timeout(Duration::from_millis(10));
    let client = tokio::time::timeout(
        Duration::from_secs(3),
        ClientConfig::default()
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .serve(StreamableHttpClientTransport::from_config(config)),
    )
    .await
    .unwrap()
    .unwrap();
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn cancellation_stops_an_in_flight_initialize_resume() {
    let resuming = Arc::new(tokio::sync::Notify::new());
    let started = resuming.clone();
    let router = Router::new().route(
        "/mcp",
        post(|| async { interrupted_initialize() }).get(move || {
            started.notify_one();
            std::future::pending::<Response<Body>>()
        }),
    );
    let transport = StreamableHttpClientTransport::from_uri(spawn(router).await);
    let cancel = transport.cancel_token();
    tokio::time::timeout(Duration::from_secs(3), async {
        let startup = tokio::spawn(().serve(transport));
        resuming.notified().await;
        cancel.cancel();
        assert!(startup.await.unwrap().is_err());
    })
    .await
    .expect("cancellation should stop the pending resume GET");
}

#[tokio::test]
async fn resumed_initialize_preserves_jsonrpc_error() {
    let pending = Arc::new(Mutex::new(None));
    let resume = pending.clone();
    let router = Router::new().route(
        "/mcp",
        post(move |body: Bytes| {
            let request: Value = serde_json::from_slice(&body).unwrap();
            *pending.lock().unwrap() = Some(request["id"].clone());
            async { interrupted_initialize() }
        })
        .get(move |headers: HeaderMap| async move {
            assert_eq!(headers["last-event-id"], "17");
            let id = resume.lock().unwrap().take().unwrap();
            sse_response(initialize_error(id), true)
        }),
    );
    assert_initialize_jsonrpc_error(spawn(router).await).await;
}

/// Accepts the first initialize as session `s1`, expires `s1` on the next
/// request, and answers the re-initialize with an error.
async fn spawn_reinit_error_server(error_over_sse: bool) -> (String, RequestLog) {
    let log = RequestLog::default();
    let initialized = Arc::new(Mutex::new(false));
    let router = Router::new().route(
        "/mcp",
        post({
            let log = log.clone();
            move |headers: HeaderMap, body: Bytes| {
                let log = log.clone();
                let initialized = initialized.clone();
                async move {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    let session_id = headers
                        .get("mcp-session-id")
                        .map(|value| value.to_str().unwrap().to_owned());
                    log.lock().unwrap().push((method.clone(), session_id));
                    let id = request["id"].clone();
                    let first_initialize = method == "initialize"
                        && !std::mem::replace(&mut *initialized.lock().unwrap(), true);
                    match method.as_str() {
                        "initialize" if first_initialize => {
                            json_response(initialize_result(id), Some("s1"))
                        }
                        "initialize" if error_over_sse => sse_response(initialize_error(id), true),
                        "initialize" => json_response(initialize_error(id), None),
                        "notifications/initialized" => {
                            Response::builder().status(202).body(Body::empty()).unwrap()
                        }
                        _ => Response::builder().status(404).body(Body::empty()).unwrap(),
                    }
                }
            }
        }),
    );
    (spawn(router).await, log)
}

async fn assert_reinit_error_fails_pending_request(error_over_sse: bool) {
    let (uri, log) = spawn_reinit_error_server(error_over_sse).await;
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(uri).reinit_on_expired_session(true),
    );
    let client = ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(transport)
        .await
        .expect("initial handshake");

    let result = tokio::time::timeout(Duration::from_secs(3), client.list_tools(None))
        .await
        .expect("pending request should fail promptly");

    let posts = log.lock().unwrap().clone();
    let s1 = Some("s1".to_owned());
    assert_eq!(
        posts,
        vec![
            ("initialize".to_owned(), None),
            ("notifications/initialized".to_owned(), s1.clone()),
            ("tools/list".to_owned(), s1),
            ("initialize".to_owned(), None),
        ],
        "no notifications/initialized or retry may follow a failed re-initialize"
    );

    let Err(ServiceError::TransportSend(error)) = result else {
        panic!("expected TransportSend error, got: {result:?}");
    };
    match error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
    {
        Some(StreamableHttpError::ReinitializationFailed(error)) => {
            assert_eq!(error.code.0, -32602);
            assert_eq!(error.message, "Unsupported protocol version");
            assert_eq!(
                error.data,
                Some(json!({ "supported": ["2024-11-05"], "requested": "1.0.0" }))
            );
        }
        other => panic!("expected ReinitializationFailed, got: {other:?}"),
    }
    let _ = client.cancel().await;
}

#[tokio::test]
async fn reinit_json_error_fails_pending_request_without_retry() {
    assert_reinit_error_fails_pending_request(false).await;
}

#[tokio::test]
async fn reinit_sse_error_fails_pending_request_without_retry() {
    assert_reinit_error_fails_pending_request(true).await;
}
