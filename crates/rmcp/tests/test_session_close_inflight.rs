#![cfg(all(
    feature = "server",
    feature = "transport-streamable-http-server",
    not(feature = "local")
))]
//! A session's HTTP DELETE is acknowledged before its worker has taken the close.
//!
//! Streamable HTTP, legacy session mode, `LocalSessionManager` with a channel capacity of 2. A
//! `tools/call` is in flight on the session; its tool has sent three progress notifications and
//! the client has read none, so two are buffered in the request's SSE channel and the session
//! worker is blocked handing over the third. The client sends `DELETE`; the server answers 202
//! (`close_session` only queues `SessionEvent::Close`). Only then is the tool allowed to return.
//! The client then reads the request's stream to its end.
//!
//! A result produced after the 202 must never reach the client: the session was closed before the
//! tool returned. The worker's `select!` takes the queued `Close` or the tool's response in either
//! order, so on the current code some of the trials deliver the result. Nor may an item be handed
//! to the stream after the 202: the client read nothing before it, so at most `CAPACITY` items
//! were in the channel then; a third progress notification was handed over after the 202.

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        ProgressNotificationParam, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use tokio::sync::Notify;
use tower_service::Service;

const CAPACITY: usize = 2;
const TRIALS: usize = 20;
const SETTLE: Duration = Duration::from_millis(200);
const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Tool {
    ready: Arc<Notify>,
    release: Arc<Notify>,
}

impl ServerHandler for Tool {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let token = context.meta.get_progress_token().expect("progress token");
        // These fill the request's SSE channel (the client reads nothing yet).
        for i in 1..=CAPACITY {
            context
                .peer
                .notify_progress(ProgressNotificationParam::new(token.clone(), i as f64))
                .await
                .expect("progress");
        }
        // The worker blocks handing this one over.
        let peer = context.peer.clone();
        let last = token.clone();
        tokio::spawn(async move {
            let _ = peer
                .notify_progress(ProgressNotificationParam::new(last, (CAPACITY + 1) as f64))
                .await;
        });
        self.ready.notify_one();
        self.release.notified().await;
        Ok(CallToolResult::success(vec![ContentBlock::text("late result")]).into())
    }
}

fn post(session: Option<&str>, body: &'static str) -> http::Request<Full<Bytes>> {
    let mut b = http::Request::builder()
        .method(http::Method::POST)
        .uri("http://localhost/mcp")
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json");
    if let Some(s) = session {
        b = b
            .header("mcp-session-id", s)
            .header("mcp-protocol-version", "2025-11-25");
    }
    b.body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap()
}

const INIT: &str = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const CALL: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"slow","arguments":{},"_meta":{"progressToken":"t1"}}}"#;

/// One trial: (progress notifications read, whether the late result was read).
async fn trial() -> anyhow::Result<(usize, bool)> {
    let ready = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let tool = Tool {
        ready: ready.clone(),
        release: release.clone(),
    };
    let mut manager = LocalSessionManager::default();
    manager.session_config.channel_capacity = CAPACITY;
    manager.session_config.sse_retry = None;
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(true)
        .with_sse_keep_alive(None);
    let mut svc: StreamableHttpService<Tool, LocalSessionManager> =
        StreamableHttpService::new(move || Ok(tool.clone()), Arc::new(manager), config);

    let init = svc.call(post(None, INIT)).await.unwrap();
    assert_eq!(init.status(), 200, "initialize");
    let session = init
        .headers()
        .get("mcp-session-id")
        .expect("session id")
        .to_str()?
        .to_owned();
    let _ = tokio::time::timeout(WAIT, init.into_body().collect()).await;
    let ack = svc.call(post(Some(&session), INITIALIZED)).await.unwrap();
    assert_eq!(ack.status(), 202, "initialized");

    let call = svc.call(post(Some(&session), CALL)).await.unwrap();
    assert_eq!(call.status(), 200, "tools/call");
    let mut stream = call.into_body();
    tokio::time::timeout(WAIT, ready.notified())
        .await
        .expect("the tool sent its progress");
    tokio::time::sleep(SETTLE).await;

    // The client closes the session.
    let delete = http::Request::builder()
        .method(http::Method::DELETE)
        .uri("http://localhost/mcp")
        .header("mcp-session-id", &session)
        .header("mcp-protocol-version", "2025-11-25")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let deleted = tokio::time::timeout(WAIT, svc.call(delete))
        .await
        .expect("DELETE answered")
        .unwrap();
    assert_eq!(deleted.status(), 202, "DELETE");

    // Only now does the tool return.
    release.notify_one();
    tokio::time::sleep(SETTLE).await;

    let mut text = String::new();
    loop {
        match tokio::time::timeout(WAIT, stream.frame()).await {
            Ok(Some(frame)) => {
                if let Ok(data) = frame.unwrap().into_data() {
                    text.push_str(&String::from_utf8_lossy(&data));
                }
            }
            Ok(None) => break,
            Err(_) => panic!("the stream did not end within {WAIT:?}; read so far: {text}"),
        }
    }
    let progress = text.matches("notifications/progress").count();
    let result = text.contains("late result");
    Ok((progress, result))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_result_after_the_session_close_is_acknowledged() -> anyhow::Result<()> {
    let (mut late_results, mut late_progress) = (0, 0);
    for _ in 0..TRIALS {
        let (progress, result) = trial().await?;
        late_progress += usize::from(progress > CAPACITY);
        late_results += usize::from(result);
    }
    println!(
        "trials={TRIALS} result_after_202={late_results} progress_beyond_buffered={late_progress}"
    );
    assert_eq!(
        late_results, 0,
        "{late_results} of {TRIALS} trials: a tools/call result produced after the session's \
         DELETE was acknowledged reached the client"
    );
    assert_eq!(
        late_progress, 0,
        "{late_progress} of {TRIALS} trials: more than {CAPACITY} progress notifications reached \
         the client, so one was handed to the stream after the DELETE was acknowledged"
    );
    Ok(())
}
