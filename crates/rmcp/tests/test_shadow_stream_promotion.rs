#![cfg(not(feature = "local"))]
//! A standalone (`GET`) SSE stream opened while another one is still connected
//! becomes a "shadow" stream. When the first stream goes away, the shadow must
//! take over: it is then the only stream the client is connected to, so the
//! server's notifications and requests have to be sent on it.
use std::{sync::Arc, time::Duration};

use futures::StreamExt;
use rmcp::{
    RoleServer, ServerHandler,
    model::{Implementation, ServerCapabilities, ServerConfig, ToolsCapability},
    service::NotificationContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::json;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const ACCEPT_SSE: &str = "text/event-stream";
const ACCEPT_BOTH: &str = "text/event-stream, application/json";

#[derive(Clone)]
struct TestServer {
    trigger: Arc<Notify>,
}

impl ServerHandler for TestServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools_with({
                    let mut tools = ToolsCapability::default();
                    tools.list_changed = Some(true);
                    tools
                })
                .build(),
        )
        .with_server_info(Implementation::new("test-server", "1.0.0"))
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let peer = context.peer.clone();
        let trigger = self.trigger.clone();
        tokio::spawn(async move {
            loop {
                trigger.notified().await;
                if peer.notify_tool_list_changed().await.is_err() {
                    break;
                }
            }
        });
    }
}

async fn start_test_server(ct: CancellationToken, trigger: Arc<Notify>) -> String {
    let server = TestServer { trigger };
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_cancellation_token(ct.child_token()),
    );
    let router = axum::Router::new().route_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!(
        "http://127.0.0.1:{}/mcp",
        listener.local_addr().unwrap().port()
    );
    tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move { ct.cancelled().await })
            .await
            .unwrap();
    });
    url
}

/// Runs the legacy handshake and returns the session id.
async fn open_session(client: &reqwest::Client, url: &str) -> String {
    let resp = client
        .post(url)
        .header("Accept", ACCEPT_BOTH)
        .header("Content-Type", "application/json")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }
        }))
        .send()
        .await
        .expect("POST initialize");
    assert!(resp.status().is_success(), "initialize should succeed");
    let session_id = resp
        .headers()
        .get("Mcp-Session-Id")
        .expect("session id header")
        .to_str()
        .unwrap()
        .to_owned();
    let resp = client
        .post(url)
        .header("Accept", ACCEPT_BOTH)
        .header("Content-Type", "application/json")
        .header("Mcp-Session-Id", &session_id)
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .expect("POST notifications/initialized");
    assert_eq!(resp.status().as_u16(), 202);
    session_id
}

async fn open_get(
    client: &reqwest::Client,
    url: &str,
    session_id: &str,
    last_event_id: Option<&str>,
) -> reqwest::Response {
    let mut request = client
        .get(url)
        .header("Accept", ACCEPT_SSE)
        .header("Mcp-Session-Id", session_id);
    if let Some(last_event_id) = last_event_id {
        request = request.header("Last-Event-ID", last_event_id);
    }
    let resp = request.send().await.expect("GET SSE stream");
    assert_eq!(resp.status(), 200);
    resp
}

async fn receives(resp: reqwest::Response, needle: &str, timeout: Duration) -> bool {
    let mut stream = resp.bytes_stream();
    tokio::time::timeout(timeout, async {
        while let Some(Ok(chunk)) = stream.next().await {
            if String::from_utf8_lossy(&chunk).contains(needle) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

/// Two standalone streams are open (the spec lets a client stay connected to
/// several SSE streams). The client closes the first one. The stream it is
/// still connected to must now get the server's notifications.
#[tokio::test]
async fn second_standalone_stream_takes_over_when_the_first_closes() {
    let ct = CancellationToken::new();
    let trigger = Arc::new(Notify::new());
    let url = start_test_server(ct.clone(), trigger.clone()).await;
    // No connection pool: dropping a response closes its connection, so the
    // server sees the first stream go away.
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let session_id = open_session(&client, &url).await;

    let first = open_get(&client, &url, &session_id, None).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let second = open_get(&client, &url, &session_id, None).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    drop(first);
    tokio::time::sleep(Duration::from_millis(500)).await;

    trigger.notify_one();

    let delivered = receives(second, "tools/list_changed", Duration::from_secs(3)).await;

    // Where did the notification go? A stream opened now gets it replayed from
    // the cache, so the server did see the first stream close and had the
    // notification ready; it just never wrote it to the connected stream.
    let third = open_get(&client, &url, &session_id, None).await;
    let replayed_to_a_new_stream =
        receives(third, "tools/list_changed", Duration::from_secs(3)).await;

    ct.cancel();
    assert!(
        delivered,
        "the only connected standalone stream never received the notification \
         (replayed to a stream opened afterwards: {replayed_to_a_new_stream})"
    );
}

/// The reconnect race: the client lost its standalone stream and reconnects
/// with `Last-Event-ID` before the server has noticed that the old connection
/// is gone. The reconnected stream must get what the server sends afterwards.
#[tokio::test]
async fn resumed_standalone_stream_takes_over_when_the_old_one_closes() {
    let ct = CancellationToken::new();
    let trigger = Arc::new(Notify::new());
    let url = start_test_server(ct.clone(), trigger.clone()).await;
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let session_id = open_session(&client, &url).await;

    let old = open_get(&client, &url, &session_id, None).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    // `0` is the id of the priming event of the standalone stream.
    let resumed = open_get(&client, &url, &session_id, Some("0")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    drop(old);
    tokio::time::sleep(Duration::from_millis(500)).await;

    trigger.notify_one();

    let delivered = receives(resumed, "tools/list_changed", Duration::from_secs(3)).await;
    ct.cancel();
    assert!(
        delivered,
        "the resumed standalone stream never received the notification sent after \
         the stream it replaced had closed"
    );
}

/// Counts how often `needle` arrives on the stream within `window`.
async fn count_received(resp: reqwest::Response, needle: &str, window: Duration) -> usize {
    let mut stream = resp.bytes_stream();
    let mut text = String::new();
    let _ = tokio::time::timeout(window, async {
        while let Some(Ok(chunk)) = stream.next().await {
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await;
    text.matches(needle).count()
}

/// A fresh second stream is not owed what the client already read on the
/// first one: after taking over it gets only what is sent from then on.
#[tokio::test]
async fn fresh_second_stream_is_not_replayed_what_the_first_delivered() {
    let ct = CancellationToken::new();
    let trigger = Arc::new(Notify::new());
    let url = start_test_server(ct.clone(), trigger.clone()).await;
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let session_id = open_session(&client, &url).await;

    let first = open_get(&client, &url, &session_id, None).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let second = open_get(&client, &url, &session_id, None).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Delivered on the first stream, which is then dropped.
    trigger.notify_one();
    assert!(receives(first, "tools/list_changed", Duration::from_secs(3)).await);
    tokio::time::sleep(Duration::from_millis(500)).await;

    trigger.notify_one();
    let received = count_received(second, "tools/list_changed", Duration::from_secs(2)).await;

    ct.cancel();
    assert_eq!(
        received, 1,
        "the second stream should get the new notification once, without the one \
         the first stream already delivered"
    );
}
