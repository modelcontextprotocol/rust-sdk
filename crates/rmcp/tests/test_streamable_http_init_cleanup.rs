#![cfg(all(
    feature = "client",
    feature = "transport-streamable-http-client-reqwest",
    not(feature = "local")
))]
//! A legacy initialize response can carry `Mcp-Session-Id` while its payload
//! is unusable. The server has already created that session, so the client
//! must DELETE it before reporting the parse failure (#1357).

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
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

#[derive(Clone, Copy, Debug)]
enum InitializeBody {
    /// One SSE event whose data is not JSON.
    Malformed,
    /// The SSE stream ends without any event.
    Empty,
}

#[derive(Debug)]
struct RecordedDelete {
    session_id: String,
    marker: Option<String>,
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

/// Starts a client that must fail to initialize, with a marker header so the
/// DELETE can be checked against the headers sent with initialize.
async fn assert_initialize_fails<C: StreamableHttpClient>(client: C, uri: &str, auto: bool) {
    let transport = StreamableHttpClientTransport::with_client(
        client,
        StreamableHttpClientTransportConfig::with_uri(uri).custom_headers(HashMap::from([(
            HeaderName::from_static(MARKER_HEADER),
            HeaderValue::from_static("from-config"),
        )])),
    );

    let result = if auto {
        tokio::time::timeout(
            TIMEOUT,
            ClientConfig::default().serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Auto {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                    legacy_version: Some(ProtocolVersion::V_2025_11_25),
                },
            ),
        )
        .await
    } else {
        tokio::time::timeout(TIMEOUT, ClientConfig::default().serve(transport)).await
    };
    assert!(
        matches!(result, Ok(Err(_))),
        "initialize must fail, not succeed or hang"
    );
}

/// Waits for the worker's DELETE and checks it was sent once, for the raw
/// session, with the initialize headers.
async fn assert_single_delete(deletes: &Mutex<Vec<RecordedDelete>>) {
    // The worker deletes the session before it exits, but `serve` may report
    // the failure first. Wait for the worker instead of racing it.
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while deletes.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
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
}

#[rstest]
#[case::legacy_malformed(false, InitializeBody::Malformed)]
#[case::legacy_empty(false, InitializeBody::Empty)]
#[case::discover_fallback_malformed(true, InitializeBody::Malformed)]
#[case::discover_fallback_empty(true, InitializeBody::Empty)]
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

/// A legacy server whose `initialize` reply is `200 application/json` with a
/// session ID and an unusable body. The built-in clients parse that body
/// themselves, so this covers the path the custom client above cannot reach.
async fn broken_json_initialize_server(
    body: &'static str,
    deletes: Arc<Mutex<Vec<RecordedDelete>>>,
) -> (String, tokio::task::JoinHandle<()>) {
    use axum::{
        Router,
        body::Bytes,
        http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
        response::IntoResponse,
        routing::post,
    };

    let post_handler = move |request: Bytes| async move {
        let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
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
            Some("initialize") => (
                StatusCode::OK,
                [
                    (CONTENT_TYPE, "application/json"),
                    (HeaderName::from_static("mcp-session-id"), RAW_SESSION),
                ],
                body,
            )
                .into_response(),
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
            });
            StatusCode::OK
        }
    };

    let router = Router::new().route("/mcp", post(post_handler).delete(delete_handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (uri, server)
}

#[rstest]
#[case::legacy_malformed(false, "{not json")]
#[case::legacy_empty(false, "")]
#[case::discover_fallback_malformed(true, "{not json")]
#[case::discover_fallback_empty(true, "")]
#[tokio::test]
async fn reqwest_failed_initialize_parse_deletes_the_raw_session(
    #[case] auto: bool,
    #[case] body: &'static str,
) {
    let deletes = Arc::<Mutex<Vec<RecordedDelete>>>::default();
    let (uri, server) = broken_json_initialize_server(body, deletes.clone()).await;

    assert_initialize_fails(reqwest::Client::new(), &uri, auto).await;
    assert_single_delete(&deletes).await;
    server.abort();
}
