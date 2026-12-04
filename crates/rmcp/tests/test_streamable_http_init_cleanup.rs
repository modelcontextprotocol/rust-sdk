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
    let transport = StreamableHttpClientTransport::with_client(
        client.clone(),
        StreamableHttpClientTransportConfig::with_uri("http://127.0.0.1/broken-initialize")
            .custom_headers(HashMap::from([(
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

    // The worker deletes the session before it exits, but `serve` may report
    // the failure first. Wait for the worker instead of racing it.
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while client.deletes.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Give a duplicate DELETE a chance to show up.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let deletes = client.deletes.lock().unwrap();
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
