#![cfg(all(
    feature = "client",
    feature = "transport-streamable-http-client-reqwest",
    not(feature = "local")
))]
//! A legacy initialize response can carry `Mcp-Session-Id` while the client
//! cannot use the reply: its body, content type, id or result is wrong, or
//! its status is 202/204 or a non-2xx error. The server has already created
//! that session, so the client must DELETE it before reporting the failure
//! (#1357). A startup the caller cancels or drops while waiting on such a
//! reply must still DELETE the session, within the cleanup budget, and the
//! worker must exit rather than wait forever. The startup cases run against
//! both built-in clients, reqwest and (on Unix) the Unix-socket client.

use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures::{StreamExt, stream::BoxStream};
use http::{HeaderName, HeaderValue};
use rmcp::{
    ServiceExt,
    model::{ClientConfig, ClientJsonRpcMessage, ProtocolVersion, ServerJsonRpcMessage},
    service::{ClientLifecycleMode, ClientServiceExt},
    transport::streamable_http_client::{
        StreamableHttpClient, StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        StreamableHttpError, StreamableHttpPostResponse,
    },
};
use rstest::rstest;
use serde_json::json;
use sse_stream::Sse;

const TIMEOUT: Duration = Duration::from_secs(2);
const RAW_SESSION: &str = "raw-session";
const MARKER_HEADER: &str = "x-test-marker";
/// The protocol version a rejected (`WrongId`) initialize reply advertises:
/// one no accepted reply uses. A server may refuse a DELETE that carries an
/// unknown version, so the client must not adopt it.
const REJECTED_VERSION: &str = "2099-01-01";
/// `max_json_response_size` for the real-client tests; the `Oversized` bodies
/// exceed it, every other reply fits.
const JSON_LIMIT: usize = 4096;

/// A JSON body larger than [`JSON_LIMIT`].
fn oversized_json() -> String {
    json!({ "jsonrpc": "2.0", "padding": "x".repeat(2 * JSON_LIMIT) }).to_string()
}

#[derive(Clone, Copy, Debug)]
enum InitializeBody {
    /// One SSE event whose data is not JSON.
    Malformed,
    /// The SSE stream ends without any event.
    Empty,
    /// One SSE event `{"result":{}}`: a success with the request's id, but
    /// not an `InitializeResult`.
    NotInitializeResult,
}

#[derive(Debug)]
struct RecordedDelete {
    session_id: String,
    marker: Option<String>,
    protocol_version: Option<String>,
}

#[derive(Clone)]
struct BrokenInitializeClient {
    body: InitializeBody,
    deletes: Arc<Mutex<Vec<RecordedDelete>>>,
}

impl StreamableHttpClient for BrokenInitializeClient {
    type Error = io::Error;

    async fn post_message(
        &self,
        _uri: Arc<str>,
        message: ClientJsonRpcMessage,
        _session_id: Option<Arc<str>>,
        _auth_header: Option<String>,
        _custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let message = serde_json::to_value(message).unwrap();
        match message["method"].as_str().unwrap() {
            // A legacy server rejects discovery, so `Auto` falls back to initialize.
            "server/discover" => Ok(StreamableHttpPostResponse::Json(
                serde_json::from_value::<ServerJsonRpcMessage>(json!({
                    "jsonrpc": "2.0", "id": message["id"],
                    "error": { "code": -32601, "message": "legacy server" },
                }))
                .unwrap(),
                None,
            )),
            "initialize" => {
                let events = match self.body {
                    InitializeBody::Malformed => vec![Ok(Sse {
                        data: Some("{not json".to_owned()),
                        ..Default::default()
                    })],
                    InitializeBody::Empty => vec![],
                    InitializeBody::NotInitializeResult => vec![Ok(Sse {
                        data: Some(
                            json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} })
                                .to_string(),
                        ),
                        ..Default::default()
                    })],
                };
                Ok(StreamableHttpPostResponse::Sse(
                    futures::stream::iter(events).boxed(),
                    Some(RAW_SESSION.to_owned()),
                ))
            }
            other => panic!("unexpected POST after a failed initialize: {other}"),
        }
    }

    async fn delete_session(
        &self,
        _uri: Arc<str>,
        session_id: Arc<str>,
        _auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.deletes.lock().unwrap().push(RecordedDelete {
            session_id: session_id.to_string(),
            marker: custom_headers
                .get(&HeaderName::from_static(MARKER_HEADER))
                .map(|value| value.to_str().unwrap().to_owned()),
            protocol_version: custom_headers
                .get(&HeaderName::from_static("mcp-protocol-version"))
                .map(|value| value.to_str().unwrap().to_owned()),
        });
        Ok(())
    }

    async fn get_stream(
        &self,
        _uri: Arc<str>,
        _session_id: Option<Arc<str>>,
        _last_event_id: Option<String>,
        _auth_header: Option<String>,
        _custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<
        BoxStream<'static, Result<sse_stream::Sse, sse_stream::Error>>,
        StreamableHttpError<Self::Error>,
    > {
        panic!("no stream may open for a session whose initialize failed")
    }
}

/// A transport with a marker header, so the DELETE can be checked against the
/// headers sent with initialize.
fn marked_transport<C: StreamableHttpClient>(
    client: C,
    uri: &str,
) -> StreamableHttpClientTransport<C> {
    StreamableHttpClientTransport::with_client(
        client,
        StreamableHttpClientTransportConfig::with_uri(uri)
            .custom_headers(HashMap::from([(
                HeaderName::from_static(MARKER_HEADER),
                HeaderValue::from_static("from-config"),
            )]))
            .max_json_response_size(JSON_LIMIT),
    )
}

/// Legacy `initialize`, or `Auto` discovery that falls back to it.
fn lifecycle(auto: bool) -> ClientLifecycleMode {
    if auto {
        ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        }
    } else {
        ClientLifecycleMode::Initialize
    }
}

/// Starts a client that must fail to initialize.
async fn assert_initialize_fails<C: StreamableHttpClient>(client: C, uri: &str, auto: bool) {
    let transport = marked_transport(client, uri);
    let result = tokio::time::timeout(
        TIMEOUT,
        ClientConfig::default().serve_with_lifecycle(transport, lifecycle(auto)),
    )
    .await;
    assert!(
        matches!(result, Ok(Err(_))),
        "initialize must fail, not succeed or hang"
    );
}

/// Checks the DELETE was sent once, for the raw session, with the initialize
/// headers. Call it as soon as the failure is reported.
async fn assert_single_delete(deletes: &Mutex<Vec<RecordedDelete>>) {
    // The DELETE must finish before the failure is reported: a caller that
    // exits on the error shuts down the runtime, which would abort a DELETE
    // still running in the background.
    assert!(
        !deletes.lock().unwrap().is_empty(),
        "the DELETE must finish before initialize reports its failure"
    );
    // Give a duplicate DELETE a chance to show up.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let deletes = deletes.lock().unwrap();
    assert_eq!(
        deletes.len(),
        1,
        "expected exactly one DELETE for the raw session, got {deletes:?}"
    );
    assert_eq!(deletes[0].session_id, RAW_SESSION);
    assert_eq!(
        deletes[0].marker.as_deref(),
        Some("from-config"),
        "DELETE must reuse the headers sent with initialize"
    );
    assert_ne!(
        deletes[0].protocol_version.as_deref(),
        Some(REJECTED_VERSION),
        "DELETE must not adopt the version of a reply the handshake rejects"
    );
}

#[rstest]
#[case::legacy_malformed(false, InitializeBody::Malformed)]
#[case::legacy_empty(false, InitializeBody::Empty)]
#[case::discover_fallback_malformed(true, InitializeBody::Malformed)]
#[case::discover_fallback_empty(true, InitializeBody::Empty)]
#[case::legacy_not_initialize_result(false, InitializeBody::NotInitializeResult)]
#[case::discover_fallback_not_initialize_result(true, InitializeBody::NotInitializeResult)]
#[tokio::test]
async fn failed_initialize_parse_deletes_the_raw_session(
    #[case] auto: bool,
    #[case] body: InitializeBody,
) {
    let client = BrokenInitializeClient {
        body,
        deletes: Arc::default(),
    };
    assert_initialize_fails(client.clone(), "http://127.0.0.1/broken-initialize", auto).await;
    assert_single_delete(&client.deletes).await;
}

/// How a legacy server breaks a startup after it has created a session.
#[derive(Clone, Copy, Debug)]
enum BrokenStartup {
    /// `200 application/json`, session ID, body that is not JSON.
    MalformedJson,
    /// `200 application/json`, session ID, empty body.
    EmptyJson,
    /// `200 application/json`, session ID, body over `max_json_response_size`.
    OversizedJson,
    /// `200 application/json`, session ID, body stream that breaks midway.
    BrokenBody,
    /// A JSON-RPC error reply that still carries a session ID.
    JsonRpcError,
    /// A good reply, but `notifications/initialized` is then rejected.
    InitializedRejected,
    /// A success whose result is not an `InitializeResult`: `{"result":{}}`.
    NotInitializeResult,
    /// An `InitializeResult` answering a different request id, advertising
    /// [`REJECTED_VERSION`].
    WrongId,
    /// `200` with a session ID and a JSON body, but no `Content-Type`.
    NoContentType,
    /// `200` with a session ID and a JSON body, labelled `text/plain`.
    TextContentType,
    /// `202 Accepted` with a session ID and no body.
    Accepted,
    /// `204 No Content` with a session ID.
    NoContent,
    /// `500 text/plain` with a session ID.
    ServerError,
    /// `429 Too Many Requests` with a session ID and `Retry-After`.
    TooManyRequests,
}

/// A legacy server that creates a session on `initialize` and then breaks the
/// startup as `startup` describes. The built-in clients parse JSON bodies
/// themselves, so this covers paths the custom client above cannot reach.
fn broken_startup_router(
    startup: BrokenStartup,
    deletes: Arc<Mutex<Vec<RecordedDelete>>>,
) -> axum::Router {
    use axum::{
        Router,
        body::Bytes,
        http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
        response::IntoResponse,
        routing::post,
    };

    let post_handler = move |request: Bytes| async move {
        let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
        let initialize_result = |id: &serde_json::Value| {
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": request["params"]["protocolVersion"],
                    "capabilities": {},
                    "serverInfo": { "name": "broken", "version": "1.0.0" },
                },
            })
        };
        let json_reply = |body: String| {
            (
                StatusCode::OK,
                [
                    (CONTENT_TYPE, "application/json"),
                    (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                ],
                body,
            )
                .into_response()
        };
        match request["method"].as_str() {
            // A legacy server rejects discovery, so `Auto` falls back to initialize.
            Some("server/discover") => (
                StatusCode::OK,
                [(CONTENT_TYPE, "application/json")],
                json!({
                    "jsonrpc": "2.0", "id": request["id"],
                    "error": { "code": -32601, "message": "legacy server" },
                })
                .to_string(),
            )
                .into_response(),
            Some("initialize") => match startup {
                BrokenStartup::MalformedJson => json_reply("{not json".to_owned()),
                BrokenStartup::EmptyJson => json_reply(String::new()),
                BrokenStartup::OversizedJson => json_reply(oversized_json()),
                BrokenStartup::BrokenBody => (
                    StatusCode::OK,
                    [
                        (CONTENT_TYPE, "application/json"),
                        (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                    ],
                    // Send the headers and a first chunk before the stream breaks,
                    // so the client has seen the session ID.
                    axum::body::Body::from_stream(
                        futures::stream::iter([
                            Ok(Bytes::from_static(b"{\"jsonrpc\":")),
                            Err(io::Error::other("connection lost")),
                        ])
                        .then(|chunk| async move {
                            if chunk.is_err() {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            chunk
                        }),
                    ),
                )
                    .into_response(),
                BrokenStartup::JsonRpcError => json_reply(
                    json!({
                        "jsonrpc": "2.0", "id": request["id"],
                        "error": { "code": -32603, "message": "cannot start a session" },
                    })
                    .to_string(),
                ),
                BrokenStartup::InitializedRejected => {
                    json_reply(initialize_result(&request["id"]).to_string())
                }
                BrokenStartup::NotInitializeResult => json_reply(
                    json!({ "jsonrpc": "2.0", "id": request["id"], "result": {} }).to_string(),
                ),
                BrokenStartup::WrongId => {
                    let mut reply = initialize_result(&json!("not-the-initialize-id"));
                    reply["result"]["protocolVersion"] = json!(REJECTED_VERSION);
                    json_reply(reply.to_string())
                }
                BrokenStartup::NoContentType => (
                    StatusCode::OK,
                    [(HeaderName::from_static("mcp-session-id"), RAW_SESSION)],
                    // A `Body`, unlike a `String`, gets no `Content-Type`.
                    axum::body::Body::from(initialize_result(&request["id"]).to_string()),
                )
                    .into_response(),
                BrokenStartup::TextContentType => (
                    StatusCode::OK,
                    [
                        (CONTENT_TYPE, "text/plain"),
                        (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                    ],
                    initialize_result(&request["id"]).to_string(),
                )
                    .into_response(),
                BrokenStartup::Accepted => (
                    StatusCode::ACCEPTED,
                    [(HeaderName::from_static("mcp-session-id"), RAW_SESSION)],
                )
                    .into_response(),
                BrokenStartup::NoContent => (
                    StatusCode::NO_CONTENT,
                    [(HeaderName::from_static("mcp-session-id"), RAW_SESSION)],
                )
                    .into_response(),
                BrokenStartup::ServerError => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    [
                        (CONTENT_TYPE, "text/plain"),
                        (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                    ],
                    "session store unavailable",
                )
                    .into_response(),
                BrokenStartup::TooManyRequests => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [
                        (HeaderName::from_static("retry-after"), "1"),
                        (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                    ],
                )
                    .into_response(),
            },
            Some("notifications/initialized") => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            other => panic!("unexpected POST after a failed initialize: {other:?}"),
        }
    };
    let delete_handler = move |headers: HeaderMap| {
        let deletes = deletes.clone();
        async move {
            deletes.lock().unwrap().push(RecordedDelete {
                session_id: headers["mcp-session-id"].to_str().unwrap().to_owned(),
                marker: headers
                    .get(MARKER_HEADER)
                    .map(|value| value.to_str().unwrap().to_owned()),
                protocol_version: headers
                    .get("mcp-protocol-version")
                    .map(|value| value.to_str().unwrap().to_owned()),
            });
            StatusCode::OK
        }
    };

    Router::new().route(
        "/mcp",
        post(post_handler)
            .delete(delete_handler)
            // No standalone SSE stream.
            .get(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    )
}

/// Serves `router` on a local TCP port and returns its `/mcp` URI.
async fn serve_tcp(router: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (uri, server)
}

#[rstest]
#[case::legacy_malformed(false, BrokenStartup::MalformedJson)]
#[case::legacy_empty(false, BrokenStartup::EmptyJson)]
#[case::legacy_oversized(false, BrokenStartup::OversizedJson)]
#[case::legacy_broken_body(false, BrokenStartup::BrokenBody)]
#[case::legacy_json_rpc_error(false, BrokenStartup::JsonRpcError)]
#[case::legacy_initialized_rejected(false, BrokenStartup::InitializedRejected)]
#[case::legacy_not_initialize_result(false, BrokenStartup::NotInitializeResult)]
#[case::legacy_wrong_id(false, BrokenStartup::WrongId)]
#[case::legacy_no_content_type(false, BrokenStartup::NoContentType)]
#[case::legacy_text_content_type(false, BrokenStartup::TextContentType)]
#[case::legacy_accepted(false, BrokenStartup::Accepted)]
#[case::legacy_no_content(false, BrokenStartup::NoContent)]
#[case::legacy_server_error(false, BrokenStartup::ServerError)]
#[case::legacy_too_many_requests(false, BrokenStartup::TooManyRequests)]
#[case::discover_fallback_malformed(true, BrokenStartup::MalformedJson)]
#[case::discover_fallback_empty(true, BrokenStartup::EmptyJson)]
#[case::discover_fallback_oversized(true, BrokenStartup::OversizedJson)]
#[case::discover_fallback_broken_body(true, BrokenStartup::BrokenBody)]
#[case::discover_fallback_json_rpc_error(true, BrokenStartup::JsonRpcError)]
#[case::discover_fallback_initialized_rejected(true, BrokenStartup::InitializedRejected)]
#[case::discover_fallback_not_initialize_result(true, BrokenStartup::NotInitializeResult)]
#[case::discover_fallback_wrong_id(true, BrokenStartup::WrongId)]
#[case::discover_fallback_no_content_type(true, BrokenStartup::NoContentType)]
#[case::discover_fallback_text_content_type(true, BrokenStartup::TextContentType)]
#[case::discover_fallback_accepted(true, BrokenStartup::Accepted)]
#[case::discover_fallback_no_content(true, BrokenStartup::NoContent)]
#[case::discover_fallback_server_error(true, BrokenStartup::ServerError)]
#[case::discover_fallback_too_many_requests(true, BrokenStartup::TooManyRequests)]
#[tokio::test]
async fn reqwest_failed_startup_deletes_the_raw_session(
    #[case] auto: bool,
    #[case] startup: BrokenStartup,
) {
    let deletes = Arc::<Mutex<Vec<RecordedDelete>>>::default();
    let (uri, server) = serve_tcp(broken_startup_router(startup, deletes.clone())).await;

    assert_initialize_fails(reqwest::Client::new(), &uri, auto).await;
    assert_single_delete(&deletes).await;
    server.abort();
}

/// Serves `router` over HTTP/1.1 on a Unix socket. `axum::serve` is not used
/// because its Unix listener support needs a `LocalSet` on Linux.
#[cfg(all(unix, feature = "transport-streamable-http-client-unix-socket"))]
fn serve_unix(
    listener: tokio::net::UnixListener,
    router: axum::Router,
) -> tokio::task::JoinHandle<()> {
    use hyper_util::rt::TokioIo;
    use tower_service::Service;

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let router = router.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(
                    move |request: hyper::Request<hyper::body::Incoming>| {
                        router.clone().call(request)
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    })
}

/// The Unix-socket client parses initialize replies itself, like reqwest, so
/// it needs the same coverage.
#[cfg(all(unix, feature = "transport-streamable-http-client-unix-socket"))]
#[rstest]
#[tokio::test]
async fn unix_socket_failed_startup_deletes_the_raw_session(
    #[values(false, true)] auto: bool,
    #[values(
        BrokenStartup::MalformedJson,
        BrokenStartup::EmptyJson,
        BrokenStartup::OversizedJson,
        BrokenStartup::BrokenBody,
        BrokenStartup::JsonRpcError,
        BrokenStartup::InitializedRejected,
        BrokenStartup::NotInitializeResult,
        BrokenStartup::WrongId,
        BrokenStartup::NoContentType,
        BrokenStartup::TextContentType,
        BrokenStartup::Accepted,
        BrokenStartup::NoContent,
        BrokenStartup::ServerError,
        BrokenStartup::TooManyRequests
    )]
    startup: BrokenStartup,
) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("mcp.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let deletes = Arc::<Mutex<Vec<RecordedDelete>>>::default();
    let server = serve_unix(listener, broken_startup_router(startup, deletes.clone()));

    let uri = "http://localhost/mcp";
    let client = rmcp::transport::UnixSocketHttpClient::new(socket.to_str().unwrap(), uri);
    assert_initialize_fails(client, uri, auto).await;
    assert_single_delete(&deletes).await;
    server.abort();
}

const FIRST_SESSION: &str = "first-session";

/// How the server breaks the re-initialization that follows a session expiry.
#[derive(Clone, Copy, Debug)]
enum BrokenReinit {
    /// `200 application/json`, session ID, unparsable body.
    MalformedJson,
    /// `200 application/json`, session ID, body over `max_json_response_size`.
    OversizedJson,
    /// `200 text/event-stream`, session ID, an event that is not JSON.
    MalformedSse,
    /// A JSON-RPC error reply that still carries a session ID.
    JsonRpcError,
    /// A good reply, but `notifications/initialized` is then rejected.
    InitializedRejected,
    /// `200` with a session ID and a JSON body, labelled `text/plain`.
    TextContentType,
    /// `200 text/event-stream`, session ID, and no event before the recovery
    /// timeout drops the re-initialization.
    NoReply,
    /// `200 application/json`, session ID, empty body.
    EmptyJson,
    /// `200 application/json`, session ID, body stream that breaks midway.
    BrokenBody,
    /// `200` with a session ID and a JSON body, but no `Content-Type`.
    NoContentType,
    /// `202 Accepted` with a session ID and no body.
    Accepted,
    /// `500 text/plain` with a session ID.
    ServerError,
    /// `{"result":{}}`: a success, but not an `InitializeResult`. The server
    /// would serve the replacement session, so only the client's own check
    /// can reject it.
    NotInitializeResult,
    /// A good `InitializeResult` answering a different request id. As with
    /// `NotInitializeResult`, the server would serve the session.
    WrongId,
}

impl BrokenReinit {
    /// Whether the server goes on to serve the replacement session it issued.
    fn serves_replacement(self) -> bool {
        matches!(self, Self::NotInitializeResult | Self::WrongId)
    }
}

/// A server that accepts one session, expires it on the next request, and
/// then breaks the client's re-initialization as `reinit` describes.
async fn expiring_session_server(
    reinit: BrokenReinit,
    deletes: Arc<Mutex<Vec<RecordedDelete>>>,
) -> (String, tokio::task::JoinHandle<()>) {
    use axum::{
        Router,
        body::Bytes,
        http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
        response::{IntoResponse, Response},
        routing::post,
    };

    fn json_reply(session_id: &'static str, body: String) -> Response {
        (
            StatusCode::OK,
            [
                (CONTENT_TYPE, "application/json"),
                (HeaderName::from_static("mcp-session-id"), session_id),
            ],
            body,
        )
            .into_response()
    }

    let initialize_count = Arc::new(Mutex::new(0));
    let post_handler = move |headers: HeaderMap, request: Bytes| {
        let initialize_count = initialize_count.clone();
        async move {
            let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
            let session = headers
                .get("mcp-session-id")
                .map(|value| value.to_str().unwrap().to_owned());
            let method = request["method"].as_str().unwrap_or_default();
            match (method, session.as_deref()) {
                ("initialize", None) => {
                    let count = {
                        let mut count = initialize_count.lock().unwrap();
                        *count += 1;
                        *count
                    };
                    let result = json!({
                        "jsonrpc": "2.0", "id": request["id"],
                        "result": {
                            "protocolVersion": request["params"]["protocolVersion"],
                            "capabilities": {},
                            "serverInfo": { "name": "expiring", "version": "1.0.0" },
                        },
                    })
                    .to_string();
                    if count == 1 {
                        return json_reply(FIRST_SESSION, result);
                    }
                    match reinit {
                        BrokenReinit::MalformedJson => {
                            json_reply(RAW_SESSION, "{not json".to_owned())
                        }
                        BrokenReinit::OversizedJson => json_reply(RAW_SESSION, oversized_json()),
                        BrokenReinit::MalformedSse => (
                            StatusCode::OK,
                            [
                                (CONTENT_TYPE, "text/event-stream"),
                                (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                            ],
                            "data: {not json\n\n",
                        )
                            .into_response(),
                        BrokenReinit::JsonRpcError => json_reply(
                            RAW_SESSION,
                            json!({
                                "jsonrpc": "2.0", "id": request["id"],
                                "error": { "code": -32603, "message": "cannot start a session" },
                            })
                            .to_string(),
                        ),
                        BrokenReinit::InitializedRejected => json_reply(RAW_SESSION, result),
                        BrokenReinit::TextContentType => (
                            StatusCode::OK,
                            [
                                (CONTENT_TYPE, "text/plain"),
                                (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                            ],
                            result,
                        )
                            .into_response(),
                        BrokenReinit::NoReply => (
                            StatusCode::OK,
                            [
                                (CONTENT_TYPE, "text/event-stream"),
                                (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                            ],
                            axum::body::Body::from_stream(futures::stream::pending::<
                                Result<Bytes, io::Error>,
                            >()),
                        )
                            .into_response(),
                        BrokenReinit::EmptyJson => json_reply(RAW_SESSION, String::new()),
                        BrokenReinit::BrokenBody => (
                            StatusCode::OK,
                            [
                                (CONTENT_TYPE, "application/json"),
                                (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                            ],
                            axum::body::Body::from_stream(
                                futures::stream::iter([
                                    Ok(Bytes::from_static(b"{\"jsonrpc\":")),
                                    Err(io::Error::other("connection lost")),
                                ])
                                .then(|chunk| async move {
                                    if chunk.is_err() {
                                        tokio::time::sleep(Duration::from_millis(50)).await;
                                    }
                                    chunk
                                }),
                            ),
                        )
                            .into_response(),
                        BrokenReinit::NoContentType => (
                            StatusCode::OK,
                            [(HeaderName::from_static("mcp-session-id"), RAW_SESSION)],
                            axum::body::Body::from(result),
                        )
                            .into_response(),
                        BrokenReinit::Accepted => (
                            StatusCode::ACCEPTED,
                            [(HeaderName::from_static("mcp-session-id"), RAW_SESSION)],
                        )
                            .into_response(),
                        BrokenReinit::ServerError => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            [
                                (CONTENT_TYPE, "text/plain"),
                                (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                            ],
                            "session store unavailable",
                        )
                            .into_response(),
                        BrokenReinit::NotInitializeResult => json_reply(
                            RAW_SESSION,
                            json!({ "jsonrpc": "2.0", "id": request["id"], "result": {} })
                                .to_string(),
                        ),
                        BrokenReinit::WrongId => json_reply(
                            RAW_SESSION,
                            json!({
                                "jsonrpc": "2.0", "id": "not-the-request",
                                "result": {
                                    "protocolVersion": request["params"]["protocolVersion"],
                                    "capabilities": {},
                                    "serverInfo": { "name": "expiring", "version": "1.0.0" },
                                },
                            })
                            .to_string(),
                        ),
                    }
                }
                ("notifications/initialized", Some(RAW_SESSION)) if reinit.serves_replacement() => {
                    StatusCode::ACCEPTED.into_response()
                }
                ("notifications/initialized", Some(RAW_SESSION)) => {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                // A client that adopted the replacement session would get its
                // retried request answered here.
                (_, Some(RAW_SESSION)) if reinit.serves_replacement() => json_reply(
                    RAW_SESSION,
                    json!({ "jsonrpc": "2.0", "id": request["id"], "result": { "tools": [] } })
                        .to_string(),
                ),
                ("notifications/initialized", Some(FIRST_SESSION)) => {
                    StatusCode::ACCEPTED.into_response()
                }
                // Any other request on the first session finds it expired.
                (_, Some(FIRST_SESSION)) => StatusCode::NOT_FOUND.into_response(),
                other => panic!("unexpected POST: {other:?}"),
            }
        }
    };
    let delete_handler = move |headers: HeaderMap| {
        let deletes = deletes.clone();
        async move {
            deletes.lock().unwrap().push(RecordedDelete {
                session_id: headers["mcp-session-id"].to_str().unwrap().to_owned(),
                marker: headers
                    .get(MARKER_HEADER)
                    .map(|value| value.to_str().unwrap().to_owned()),
                protocol_version: headers
                    .get("mcp-protocol-version")
                    .map(|value| value.to_str().unwrap().to_owned()),
            });
            StatusCode::OK
        }
    };

    let router = Router::new().route(
        "/mcp",
        post(post_handler)
            .delete(delete_handler)
            // No standalone SSE stream.
            .get(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (uri, server)
}

#[rstest]
#[case::malformed_json(BrokenReinit::MalformedJson)]
#[case::oversized_json(BrokenReinit::OversizedJson)]
#[case::malformed_sse(BrokenReinit::MalformedSse)]
#[case::json_rpc_error(BrokenReinit::JsonRpcError)]
#[case::initialized_rejected(BrokenReinit::InitializedRejected)]
#[case::text_content_type(BrokenReinit::TextContentType)]
#[case::no_reply_before_timeout(BrokenReinit::NoReply)]
#[case::empty_json(BrokenReinit::EmptyJson)]
#[case::broken_body(BrokenReinit::BrokenBody)]
#[case::no_content_type(BrokenReinit::NoContentType)]
#[case::accepted(BrokenReinit::Accepted)]
#[case::server_error(BrokenReinit::ServerError)]
#[case::not_initialize_result(BrokenReinit::NotInitializeResult)]
#[case::wrong_id(BrokenReinit::WrongId)]
#[tokio::test]
async fn failed_reinitialization_deletes_the_replacement_session(#[case] reinit: BrokenReinit) {
    let deletes = Arc::<Mutex<Vec<RecordedDelete>>>::default();
    let (uri, server) = expiring_session_server(reinit, deletes.clone()).await;

    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::new(),
        StreamableHttpClientTransportConfig::with_uri(uri)
            .custom_headers(HashMap::from([(
                HeaderName::from_static(MARKER_HEADER),
                HeaderValue::from_static("from-config"),
            )]))
            // Well inside TIMEOUT, so `NoReply` hits the recovery timeout.
            .session_recovery_timeout(Duration::from_millis(300))
            .max_json_response_size(JSON_LIMIT),
    );
    let client = tokio::time::timeout(TIMEOUT, ClientConfig::default().serve(transport))
        .await
        .expect("first initialize must not hang")
        .expect("first initialize must succeed");

    // The first session has expired, so this request triggers recovery.
    let result = tokio::time::timeout(TIMEOUT, client.peer().list_tools(None))
        .await
        .expect("the request must fail, not hang");
    assert!(result.is_err(), "recovery must fail, got {result:?}");

    // Only the replacement session matters here: the expired first session
    // is the worker's to clean up when the client closes.
    let replacement_deletes = Mutex::new(
        std::mem::take(&mut *deletes.lock().unwrap())
            .into_iter()
            .filter(|delete| delete.session_id == RAW_SESSION)
            .collect(),
    );
    assert_single_delete(&replacement_deletes).await;

    drop(client);
    server.abort();
}

/// A server for the adapter contract tests. `/accepted` answers `202` with a
/// session ID. `/challenge` answers `401` with a `WWW-Authenticate` challenge
/// and a session ID.
fn contract_router() -> axum::Router {
    use axum::{Router, http::StatusCode, response::IntoResponse, routing::post};

    let session = || (HeaderName::from_static("mcp-session-id"), RAW_SESSION);
    Router::new()
        .route(
            "/accepted",
            post(move || async move { (StatusCode::ACCEPTED, [session()]).into_response() }),
        )
        .route(
            "/challenge",
            post(move || async move {
                (
                    StatusCode::UNAUTHORIZED,
                    [
                        (
                            HeaderName::from_static("www-authenticate"),
                            r#"Bearer resource_metadata="http://127.0.0.1/meta""#,
                        ),
                        session(),
                    ],
                )
                    .into_response()
            }),
        )
}

fn client_request(method: &str) -> ClientJsonRpcMessage {
    let params = match method {
        "initialize" => json!({
            "protocolVersion": ProtocolVersion::V_2025_11_25,
            "capabilities": {},
            "clientInfo": { "name": "contract", "version": "1.0.0" },
        }),
        _ => json!({}),
    };
    serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
    }))
    .unwrap()
}

/// What a built-in client must return so the worker can clean up: an
/// `initialize` reply it cannot use keeps the session ID, an auth challenge
/// stays unwrapped for `AuthClient`, and other requests are unaffected.
async fn assert_adapter_contract<C: StreamableHttpClient>(client: C, base: &str) {
    let post = |path: &str, method: &str| {
        client.post_message_with_response_limits(
            format!("{base}{path}").into(),
            client_request(method),
            None,
            None,
            HashMap::new(),
            Default::default(),
        )
    };

    match post("/accepted", "initialize").await {
        Err(StreamableHttpError::UnusableInitializeResponse { session_id, error }) => {
            assert_eq!(session_id, RAW_SESSION);
            assert!(
                matches!(*error, StreamableHttpError::UnexpectedServerResponse(_)),
                "unexpected inner error: {error:?}"
            );
        }
        other => panic!("a 202 initialize must keep its session ID, got {other:?}"),
    }
    assert!(
        matches!(
            post("/challenge", "initialize").await,
            Err(StreamableHttpError::AuthRequired(_))
        ),
        "an auth challenge must reach AuthClient unwrapped"
    );
    assert!(
        matches!(
            post("/accepted", "tools/list").await,
            Ok(StreamableHttpPostResponse::Accepted)
        ),
        "only initialize replies are wrapped"
    );
}

#[tokio::test]
async fn reqwest_initialize_reply_contract() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, contract_router()).await.unwrap();
    });
    assert_adapter_contract(reqwest::Client::new(), &base).await;
    server.abort();
}

#[cfg(all(unix, feature = "transport-streamable-http-client-unix-socket"))]
#[tokio::test]
async fn unix_socket_initialize_reply_contract() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("mcp.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = serve_unix(listener, contract_router());
    let base = "http://localhost";
    let client = rmcp::transport::UnixSocketHttpClient::new(
        socket.to_str().unwrap(),
        "http://localhost/mcp",
    );
    assert_adapter_contract(client, base).await;
    server.abort();
}

/// When a cancellation test stops waiting for startup.
const CANCEL_AFTER: Duration = Duration::from_millis(150);
/// The worker's whole cleanup budget after a cancellation, plus a margin.
const CLEANUP_BUDGET: Duration = Duration::from_secs(7);

/// Sets its flag when dropped: the server's response body, or the handler
/// holding a request open, was released because the client let go.
struct ReleaseGuard(Arc<AtomicBool>);

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// How a legacy server keeps startup waiting after it created a session.
#[derive(Clone, Copy, Debug)]
enum Hang {
    /// `initialize`: `200 text/event-stream` with a session ID and no event.
    SseReply,
    /// `initialize`: `200 application/json` with a session ID. The unusable
    /// body finishes only after the client has been cancelled. This guards the
    /// grace period: a worker that dropped the POST on cancellation would
    /// never see the session ID.
    SlowJsonBody,
    /// `initialize`: `200 application/json` with a session ID. The body never
    /// finishes, so the session ID never leaves the client's body read.
    StalledJsonBody,
    /// `initialize` succeeds, and `notifications/initialized` gets no answer.
    InitializedNotification,
}

/// How the caller stops waiting for startup.
#[derive(Clone, Copy, Debug)]
enum Cancel {
    /// `serve` runs under a timeout that drops it.
    DropServe,
    /// `serve` is given a cancellation token that is then cancelled.
    Token,
}

fn hanging_startup_router(
    hang: Hang,
    deletes: Arc<Mutex<Vec<RecordedDelete>>>,
    released: Arc<AtomicBool>,
) -> axum::Router {
    use axum::{
        Router,
        body::{Body, Bytes},
        http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
        response::IntoResponse,
        routing::post,
    };

    let post_handler = move |request: Bytes| {
        let released = released.clone();
        async move {
            let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
            // Only a response or request the server holds open carries one.
            let guard = || ReleaseGuard(released.clone());
            // Yields `chunks`, then waits forever, holding `guard` until the
            // client drops the response.
            let held_body = |chunks: Vec<Result<Bytes, io::Error>>, guard: ReleaseGuard| {
                Body::from_stream(
                    futures::stream::iter(chunks)
                        .chain(futures::stream::pending())
                        .map(move |chunk| {
                            let _ = &guard;
                            chunk
                        }),
                )
            };
            let headers = |content_type: &'static str| {
                [
                    (CONTENT_TYPE, content_type),
                    (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                ]
            };
            match (request["method"].as_str(), hang) {
                // A legacy server rejects discovery, so `Auto` falls back.
                (Some("server/discover"), _) => (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "application/json")],
                    json!({
                        "jsonrpc": "2.0", "id": request["id"],
                        "error": { "code": -32601, "message": "legacy server" },
                    })
                    .to_string(),
                )
                    .into_response(),
                (Some("initialize"), Hang::SseReply) => (
                    StatusCode::OK,
                    headers("text/event-stream"),
                    held_body(vec![], guard()),
                )
                    .into_response(),
                (Some("initialize"), Hang::SlowJsonBody) => {
                    let guard = guard();
                    let slow = futures::stream::iter([
                        Bytes::from_static(b"{\"jsonrpc\":"),
                        Bytes::from_static(b"not json"),
                    ])
                    .then(|chunk| async move {
                        if chunk.starts_with(b"not") {
                            tokio::time::sleep(CANCEL_AFTER * 3).await;
                        }
                        Ok::<_, io::Error>(chunk)
                    })
                    .map(move |chunk| {
                        let _ = &guard;
                        chunk
                    });
                    (
                        StatusCode::OK,
                        headers("application/json"),
                        Body::from_stream(slow),
                    )
                        .into_response()
                }
                (Some("initialize"), Hang::StalledJsonBody) => (
                    StatusCode::OK,
                    headers("application/json"),
                    held_body(vec![Ok(Bytes::from_static(b"{\"jsonrpc\":"))], guard()),
                )
                    .into_response(),
                (Some("initialize"), Hang::InitializedNotification) => (
                    StatusCode::OK,
                    headers("application/json"),
                    json!({
                        "jsonrpc": "2.0", "id": request["id"],
                        "result": {
                            "protocolVersion": request["params"]["protocolVersion"],
                            "capabilities": {},
                            "serverInfo": { "name": "hanging", "version": "1.0.0" },
                        },
                    })
                    .to_string(),
                )
                    .into_response(),
                (Some("notifications/initialized"), Hang::InitializedNotification) => {
                    // Hold the request open until the client gives up on it.
                    let _guard = guard();
                    futures::future::pending::<()>().await;
                    unreachable!()
                }
                other => panic!("unexpected POST: {other:?}"),
            }
        }
    };
    let delete_handler = move |headers: HeaderMap| {
        let deletes = deletes.clone();
        async move {
            deletes.lock().unwrap().push(RecordedDelete {
                session_id: headers["mcp-session-id"].to_str().unwrap().to_owned(),
                marker: headers
                    .get(MARKER_HEADER)
                    .map(|value| value.to_str().unwrap().to_owned()),
                protocol_version: headers
                    .get("mcp-protocol-version")
                    .map(|value| value.to_str().unwrap().to_owned()),
            });
            StatusCode::OK
        }
    };

    Router::new().route(
        "/mcp",
        post(post_handler)
            .delete(delete_handler)
            .get(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    )
}

/// Starts a client and stops waiting for it partway through startup.
async fn cancel_startup<C: StreamableHttpClient>(client: C, uri: &str, auto: bool, how: Cancel) {
    let transport = marked_transport(client, uri);
    match how {
        Cancel::DropServe => {
            let result = tokio::time::timeout(
                CANCEL_AFTER,
                ClientConfig::default().serve_with_lifecycle(transport, lifecycle(auto)),
            )
            .await;
            assert!(
                result.is_err(),
                "startup must still be waiting, got {result:?}"
            );
        }
        Cancel::Token => {
            let ct = tokio_util::sync::CancellationToken::new();
            let serve = rmcp::service::serve_client_with_lifecycle_and_ct(
                ClientConfig::default(),
                transport,
                lifecycle(auto),
                ct.clone(),
            );
            let cancel = async {
                tokio::time::sleep(CANCEL_AFTER).await;
                ct.cancel();
            };
            let (result, ()) = tokio::join!(tokio::time::timeout(TIMEOUT, serve), cancel);
            assert!(
                matches!(result, Ok(Err(_))),
                "a cancelled startup must fail, not succeed or hang"
            );
        }
    }
}

/// Waits up to `within` for `condition`.
async fn eventually(within: Duration, condition: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    condition()
}

/// A startup cancelled while the server holds it open still deletes the
/// session the server issued, and the worker exits instead of waiting forever.
/// There is no caller left to report to, so the DELETE is only required to
/// happen within the cleanup budget.
#[rstest]
#[tokio::test]
async fn cancelled_startup_deletes_the_raw_session(
    #[values(false, true)] auto: bool,
    #[values(Cancel::DropServe, Cancel::Token)] how: Cancel,
    #[values(Hang::SseReply, Hang::SlowJsonBody, Hang::InitializedNotification)] hang: Hang,
) {
    let deletes = Arc::<Mutex<Vec<RecordedDelete>>>::default();
    let released = Arc::new(AtomicBool::new(false));
    let (uri, server) = serve_tcp(hanging_startup_router(
        hang,
        deletes.clone(),
        released.clone(),
    ))
    .await;

    cancel_startup(reqwest::Client::new(), &uri, auto, how).await;
    assert!(
        eventually(TIMEOUT, || !deletes.lock().unwrap().is_empty()).await,
        "the cancelled startup must delete the session"
    );
    assert_single_delete(&deletes).await;
    assert!(
        eventually(TIMEOUT, || released.load(Ordering::SeqCst)).await,
        "the worker must let go of the response it was waiting on"
    );
    server.abort();
}

/// The session ID of a JSON reply is read with its body, so a body that never
/// finishes keeps it out of reach. The worker gives up within its cleanup
/// budget rather than waiting forever, and has no session to delete.
#[rstest]
#[tokio::test]
async fn cancelled_startup_gives_up_on_a_stalled_body(#[values(false, true)] auto: bool) {
    let deletes = Arc::<Mutex<Vec<RecordedDelete>>>::default();
    let released = Arc::new(AtomicBool::new(false));
    let (uri, server) = serve_tcp(hanging_startup_router(
        Hang::StalledJsonBody,
        deletes.clone(),
        released.clone(),
    ))
    .await;

    cancel_startup(reqwest::Client::new(), &uri, auto, Cancel::DropServe).await;
    assert!(
        eventually(CLEANUP_BUDGET, || released.load(Ordering::SeqCst)).await,
        "the worker must give up on the body within its cleanup budget"
    );
    assert!(deletes.lock().unwrap().is_empty());
    server.abort();
}

#[cfg(all(unix, feature = "transport-streamable-http-client-unix-socket"))]
#[rstest]
#[tokio::test]
async fn unix_socket_cancelled_startup_deletes_the_raw_session(
    #[values(false, true)] auto: bool,
    #[values(Hang::SseReply, Hang::SlowJsonBody, Hang::InitializedNotification)] hang: Hang,
) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("mcp.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let deletes = Arc::<Mutex<Vec<RecordedDelete>>>::default();
    let released = Arc::new(AtomicBool::new(false));
    let server = serve_unix(
        listener,
        hanging_startup_router(hang, deletes.clone(), released.clone()),
    );

    let uri = "http://localhost/mcp";
    let client = rmcp::transport::UnixSocketHttpClient::new(socket.to_str().unwrap(), uri);
    cancel_startup(client, uri, auto, Cancel::DropServe).await;
    assert!(
        eventually(TIMEOUT, || !deletes.lock().unwrap().is_empty()).await,
        "the cancelled startup must delete the session"
    );
    assert_single_delete(&deletes).await;
    assert!(
        eventually(TIMEOUT, || released.load(Ordering::SeqCst)).await,
        "the worker must let go of the response it was waiting on"
    );
    server.abort();
}
