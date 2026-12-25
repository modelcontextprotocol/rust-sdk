#![cfg(all(
    feature = "client",
    feature = "transport-streamable-http-client",
    feature = "transport-streamable-http-client-reqwest",
    not(feature = "local")
))]

//! A server may send named SSE events (for example `event: ping`) on the
//! initialize response stream before the JSON-RPC result. The client must
//! skip them instead of trying to parse their data as JSON-RPC.

use std::time::Duration;

use axum::{
    Router,
    body::{Body, Bytes},
    http::Response,
    routing::post,
};
use rmcp::{ServiceExt, service::ClientInitializeError, transport::StreamableHttpClientTransport};
use serde_json::{Value, json};

fn initialize_result(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "serverInfo": { "name": "mock", "version": "1" }
        }
    })
}

/// Answers initialize over SSE with `prelude` written before the result event.
async fn spawn_server(prelude: &'static str) -> String {
    let router = Router::new().route(
        "/mcp",
        post(move |body: Bytes| async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            match request["method"].as_str().unwrap_or_default() {
                "initialize" => {
                    let result = initialize_result(request["id"].clone());
                    Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(format!("{prelude}data: {result}\n\n")))
                        .unwrap()
                }
                "notifications/initialized" => {
                    Response::builder().status(202).body(Body::empty()).unwrap()
                }
                _ => Response::builder().status(404).body(Body::empty()).unwrap(),
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}/mcp")
}

async fn serve(uri: String) -> Result<(), ClientInitializeError> {
    tokio::time::timeout(
        Duration::from_secs(3),
        ().serve(StreamableHttpClientTransport::from_uri(uri)),
    )
    .await
    .expect("serve() should not hang")
    .map(|_client| ())
}

#[tokio::test]
async fn initialize_skips_named_ping_event_before_result() {
    let uri = spawn_server("event: ping\ndata: keepalive\n\n").await;
    serve(uri).await.expect("initialize should succeed");
}

#[tokio::test]
async fn initialize_skips_several_named_events_before_result() {
    let uri = spawn_server(
        "event: ping\ndata: keepalive\n\nevent: endpoint\ndata: {\"not\":\"jsonrpc\"}\n\n",
    )
    .await;
    serve(uri).await.expect("initialize should succeed");
}

#[tokio::test]
async fn initialize_explicit_message_event_is_still_parsed() {
    let uri = spawn_server("event: message\ndata: not json\n\n").await;
    // The bad payload must not be skipped (a valid result follows it, so
    // skipping would make initialize succeed). How the failure surfaces
    // depends on the `local` feature: a transport error, or a closed
    // connection once the worker stops on that error.
    match serve(uri).await {
        Err(ClientInitializeError::TransportError { error, .. }) => {
            assert!(
                error.to_string().contains("Deserialize error"),
                "expected a deserialize error, got: {error}"
            );
        }
        Err(ClientInitializeError::ConnectionClosed(_)) => {}
        other => panic!("expected initialize to fail on the malformed message, got: {other:?}"),
    }
}
