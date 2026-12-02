//! A receiver SHOULD NOT send a response for a request it has already been told
//! to cancel. This drives a real stdio server with raw JSON-RPC: the tool blocks
//! until the request is cancelled, so its result is only produced *after* the
//! cancellation — the service loop must drop it rather than write it to the wire.

#[cfg(all(feature = "client", not(feature = "local")))]
use std::sync::Arc;
use std::{collections::BTreeSet, process::Stdio, time::Duration};

#[cfg(all(feature = "client", not(feature = "local")))]
use rmcp::{
    ClientHandler, RoleClient,
    model::{
        CancelledNotification, CancelledNotificationParam, ClientJsonRpcMessage, ClientRequest,
        ClientResult, ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction,
        ElicitationSchema, PingRequest, RequestId, ServerJsonRpcMessage, ServerNotification,
        ServerRequest, ServerResult,
    },
    service::{PeerRequestOptions, QuitReason, serve_directly},
    transport::{IntoTransport, Transport},
};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ServerCapabilities,
        ServerConfig,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
};

const HELPER_ENV: &str = "RMCP_CANCELLED_RESPONSE_HELPER";
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const STRING_REQUEST_ID: &str = "tool-request-2";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_request_receives_no_response() -> anyhow::Result<()> {
    let mut child = spawn_helper();
    let mut writer = child.stdin.take().expect("helper stdin");
    let stdout = child.stdout.take().expect("helper stdout");
    let mut reader = BufReader::new(stdout);

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "raw-test-client", "version": "0.0.0" }
            }
        }),
    )
    .await?;
    collect_ids_until(&mut reader, "1", READ_TIMEOUT).await?;
    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await?;

    // Start a request that blocks until cancelled, then cancel it. Its response is
    // produced only after the cancellation arrives, so it must be suppressed.
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": STRING_REQUEST_ID,
            "method": "tools/call",
            "params": { "name": "wait-for-cancel", "arguments": {} }
        }),
    )
    .await?;
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": "unrelated-request" }
        }),
    )
    .await?;
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": STRING_REQUEST_ID }
        }),
    )
    .await?;
    // A ping proves the server is alive past the cancellation, so the absence of
    // a cancelled response is genuine suppression rather than a dead connection.
    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
    )
    .await?;

    let seen = collect_ids_until(&mut reader, "3", READ_TIMEOUT).await?;
    assert!(seen.contains("3"));
    assert!(!seen.contains(STRING_REQUEST_ID));

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "complete-unless-cancelled", "arguments": {} }
        }),
    )
    .await?;
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": "4" }
        }),
    )
    .await?;
    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }),
    )
    .await?;

    let seen = collect_ids_until(&mut reader, "5", READ_TIMEOUT).await?;
    assert!(seen.contains("4"), "string and numeric IDs must not alias");
    assert!(seen.contains("5"));

    drop(writer);
    wait_for_child(&mut child).await;
    Ok(())
}

struct WaitForCancelServer;

impl ServerHandler for WaitForCancelServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if request.name == "complete-unless-cancelled" {
            tokio::select! {
                _ = context.ct.cancelled() => {}
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            return Ok(CallToolResult::success(vec![ContentBlock::text("completed")]).into());
        }
        context.ct.cancelled().await;
        Ok(CallToolResult::success(vec![ContentBlock::text("late response")]).into())
    }
}

#[cfg(all(feature = "client", not(feature = "local")))]
#[derive(Clone)]
struct WaitForReverseCancelClient {
    events: tokio::sync::mpsc::UnboundedSender<&'static str>,
    finish: Option<Arc<tokio::sync::Notify>>,
    return_error: bool,
}

#[cfg(all(feature = "client", not(feature = "local")))]
impl ClientHandler for WaitForReverseCancelClient {
    async fn create_elicitation(
        &self,
        _request: ElicitRequestParams,
        context: rmcp::service::RequestContext<RoleClient>,
    ) -> Result<ElicitResult, McpError> {
        self.events.send("started").expect("test is listening");
        context.ct.cancelled().await;
        self.events.send("cancelled").expect("test is listening");
        if let Some(finish) = &self.finish {
            finish.notified().await;
        }
        if self.return_error {
            return Err(McpError::internal_error("late handler error", None));
        }
        Ok(ElicitResult::new(ElicitationAction::Decline))
    }
}

#[cfg(all(feature = "client", not(feature = "local")))]
#[rstest::rstest]
#[case::initialize("initialize")]
#[case::direct_legacy("direct-legacy")]
#[case::direct_unknown("direct-unknown")]
#[tokio::test]
async fn peer_cancels_reverse_request_without_cancelling_outbound_request(
    #[case] startup: &str,
    #[values(false, true)] equal_ids: bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(READ_TIMEOUT, reverse_cancellation(startup, equal_ids)).await??;
    Ok(())
}

#[cfg(all(feature = "client", not(feature = "local")))]
async fn reverse_cancellation(startup: &str, equal_ids: bool) -> anyhow::Result<()> {
    use rmcp::model::ProtocolVersion;
    let (client_transport, server_transport) = tokio::io::duplex(4096);
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let handler = WaitForReverseCancelClient {
        events: events_tx,
        finish: None,
        return_error: false,
    };
    let mut server = IntoTransport::<RoleServer, _, _>::into_transport(server_transport);
    let mut info = ServerConfig::default();
    info.protocol_version = ProtocolVersion::V_2025_11_25;
    let client = if startup == "initialize" {
        let (client, handshake) = tokio::join!(handler.serve(client_transport), async {
            let Some(ClientJsonRpcMessage::Request(request)) = server.receive().await else {
                panic!("expected initialize request");
            };
            assert!(matches!(
                request.request,
                ClientRequest::InitializeRequest(_)
            ));
            server
                .send(ServerJsonRpcMessage::response(
                    ServerResult::InitializeResult(info.clone()),
                    request.id,
                ))
                .await?;
            assert!(matches!(
                server.receive().await,
                Some(ClientJsonRpcMessage::Notification(_))
            ));
            anyhow::Ok(())
        });
        handshake?;
        client?
    } else {
        let peer_info = (startup == "direct-legacy").then(|| info.into());
        serve_directly::<RoleClient, _, _, _, _>(handler, client_transport, peer_info)
    };
    let mut outbound = client
        .send_cancellable_request(
            ClientRequest::PingRequest(PingRequest {
                method: Default::default(),
                extensions: Default::default(),
            }),
            PeerRequestOptions::no_options(),
        )
        .await?;
    let Some(ClientJsonRpcMessage::Request(outbound_request)) = server.receive().await else {
        panic!("expected outbound ping request");
    };
    let id = if equal_ids {
        outbound_request.id.clone()
    } else {
        RequestId::String("elicitation-1".into())
    };
    let mut request = reverse_elicitation("elicitation-1");
    if let ServerJsonRpcMessage::Request(request) = &mut request {
        request.id = id.clone();
    }
    server.send(request).await?;
    assert_eq!(events_rx.recv().await, Some("started"));
    let unknown = if equal_ids {
        RequestId::String(id.to_string().into())
    } else {
        outbound_request.id.clone()
    };
    for cancel_id in [unknown, RequestId::String("unknown".into())] {
        server.send(cancel_notification(cancel_id)).await?;
    }
    exchange_ping(&mut server, "before-cancel").await?;
    assert!(matches!(
        events_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        outbound.rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    // A cancellation can arrive after its response was already delivered.
    server
        .send(cancel_notification(RequestId::String(
            "before-cancel".into(),
        )))
        .await?;
    server.send(cancel_notification(id)).await?;
    assert_eq!(events_rx.recv().await, Some("cancelled"));
    exchange_ping(&mut server, "after-cancel").await?;
    assert!(matches!(
        outbound.rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    server
        .send(ServerJsonRpcMessage::response(
            ServerResult::empty(()),
            outbound_request.id,
        ))
        .await?;
    assert!(matches!(
        outbound.await_response().await?,
        ServerResult::EmptyResult(_)
    ));

    client.cancel().await?;
    assert!(
        server.receive().await.is_none(),
        "no late response after handler drain"
    );
    Ok(())
}

#[cfg(all(feature = "client", not(feature = "local")))]
fn cancel_notification(id: RequestId) -> ServerJsonRpcMessage {
    ServerJsonRpcMessage::notification(
        CancelledNotification::new(CancelledNotificationParam::new(
            Some(id),
            Some("request cancelled".to_owned()),
        ))
        .into(),
    )
}

#[cfg(all(feature = "client", not(feature = "local")))]
async fn exchange_ping(server: &mut impl Transport<RoleServer>, id: &str) -> anyhow::Result<()> {
    server
        .send(ServerJsonRpcMessage::request(
            PingRequest {
                method: Default::default(),
                extensions: Default::default(),
            }
            .into(),
            RequestId::String(id.into()),
        ))
        .await?;
    let Some(ClientJsonRpcMessage::Response(response)) = server.receive().await else {
        panic!("expected ping response");
    };
    assert_eq!(response.id, RequestId::String(id.into()));
    assert!(matches!(response.result, ClientResult::EmptyResult(_)));
    Ok(())
}

#[cfg(all(feature = "client", not(feature = "local")))]
struct ChannelClientTransport {
    incoming: tokio::sync::mpsc::UnboundedReceiver<ServerJsonRpcMessage>,
    outgoing: tokio::sync::mpsc::UnboundedSender<ClientJsonRpcMessage>,
    eof_observed: Arc<tokio::sync::Notify>,
}

#[cfg(all(feature = "client", not(feature = "local")))]
impl Transport<RoleClient> for ChannelClientTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let outgoing = self.outgoing.clone();
        async move {
            outgoing.send(item).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "test receiver closed")
            })
        }
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        let message = self.incoming.recv().await;
        if message.is_none() {
            self.eof_observed.notify_one();
        }
        message
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[cfg(all(feature = "client", not(feature = "local")))]
fn reverse_elicitation(id: &str) -> ServerJsonRpcMessage {
    ServerJsonRpcMessage::request(
        ServerRequest::ElicitRequest(ElicitRequest::new(
            ElicitRequestParams::FormElicitationParams {
                meta: None,
                message: "Continue the operation?".to_owned(),
                requested_schema: ElicitationSchema::builder()
                    .build()
                    .expect("empty elicitation schema is valid"),
            },
        )),
        RequestId::String(id.into()),
    )
}

#[cfg(all(feature = "client", not(feature = "local")))]
#[tokio::test]
async fn graceful_close_drains_uncancelled_reverse_response() -> anyhow::Result<()> {
    const REVERSE_REQUEST_ID: &str = "elicitation-close-drain";

    let (to_client, incoming) = tokio::sync::mpsc::unbounded_channel();
    let (outgoing, mut from_client) = tokio::sync::mpsc::unbounded_channel();
    let eof_observed = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut client = serve_directly::<RoleClient, _, _, _, _>(
        WaitForReverseCancelClient {
            events: events_tx,
            finish: Some(finish.clone()),
            return_error: false,
        },
        ChannelClientTransport {
            incoming,
            outgoing,
            eof_observed,
        },
        None,
    );

    to_client.send(reverse_elicitation(REVERSE_REQUEST_ID))?;
    assert_eq!(events_rx.recv().await, Some("started"));

    let (close_result, cancellation_event) = tokio::join!(client.close(), async {
        let event = events_rx.recv().await;
        finish.notify_one();
        event
    });
    assert!(matches!(close_result?, QuitReason::Cancelled));
    assert_eq!(cancellation_event, Some("cancelled"));

    let Some(ClientJsonRpcMessage::Response(response)) =
        tokio::time::timeout(READ_TIMEOUT, from_client.recv()).await?
    else {
        panic!("expected in-flight response during graceful close");
    };
    assert_eq!(response.id, RequestId::String(REVERSE_REQUEST_ID.into()));
    Ok(())
}

#[cfg(all(feature = "client", not(feature = "local")))]
#[tokio::test]
async fn cancelled_reverse_request_stays_suppressed_during_eof_drain() -> anyhow::Result<()> {
    for return_error in [false, true] {
        tokio::time::timeout(
            READ_TIMEOUT,
            cancelled_reverse_response_at_eof(return_error),
        )
        .await??;
    }
    Ok(())
}

#[cfg(all(feature = "client", not(feature = "local")))]
async fn cancelled_reverse_response_at_eof(return_error: bool) -> anyhow::Result<()> {
    const REVERSE_REQUEST_ID: &str = "elicitation-before-eof";

    let (to_client, incoming) = tokio::sync::mpsc::unbounded_channel();
    let (outgoing, mut from_client) = tokio::sync::mpsc::unbounded_channel();
    let eof_observed = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let client = serve_directly::<RoleClient, _, _, _, _>(
        WaitForReverseCancelClient {
            events: events_tx,
            finish: Some(finish.clone()),
            return_error,
        },
        ChannelClientTransport {
            incoming,
            outgoing,
            eof_observed: eof_observed.clone(),
        },
        None,
    );

    to_client.send(reverse_elicitation(REVERSE_REQUEST_ID))?;
    assert_eq!(
        tokio::time::timeout(READ_TIMEOUT, events_rx.recv()).await?,
        Some("started")
    );

    to_client.send(ServerJsonRpcMessage::notification(
        ServerNotification::CancelledNotification(CancelledNotification::new(
            CancelledNotificationParam::new(
                Some(RequestId::String(REVERSE_REQUEST_ID.into())),
                Some("user cancelled".to_owned()),
            ),
        )),
    ))?;
    assert_eq!(
        tokio::time::timeout(READ_TIMEOUT, events_rx.recv()).await?,
        Some("cancelled")
    );

    let eof = eof_observed.notified();
    drop(to_client);
    tokio::time::timeout(READ_TIMEOUT, eof).await?;
    finish.notify_one();

    assert!(
        matches!(
            tokio::time::timeout(READ_TIMEOUT, client.waiting()).await??,
            QuitReason::Closed
        ),
        "client must close after input EOF"
    );
    assert!(
        from_client.recv().await.is_none(),
        "cancelled reverse request must not be sent during EOF drain (return_error={return_error})"
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_response_helper() -> anyhow::Result<()> {
    if std::env::var(HELPER_ENV).as_deref() != Ok("1") {
        return Ok(());
    }
    run_helper_server().await?;
    Ok(())
}

#[cfg(feature = "local")]
async fn run_helper_server() -> anyhow::Result<()> {
    tokio::task::LocalSet::new()
        .run_until(serve_helper_stdio())
        .await
}

#[cfg(not(feature = "local"))]
async fn run_helper_server() -> anyhow::Result<()> {
    serve_helper_stdio().await
}

async fn serve_helper_stdio() -> anyhow::Result<()> {
    let server = WaitForCancelServer.serve(rmcp::transport::stdio()).await?;
    server.waiting().await?;
    Ok(())
}

fn spawn_helper() -> Child {
    let exe = std::env::current_exe().expect("current test exe");
    Command::new(exe)
        .arg("--exact")
        .arg("cancelled_response_helper")
        .arg("--quiet")
        .arg("--nocapture")
        .arg("--test-threads")
        .arg("1")
        .env(HELPER_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn helper")
}

async fn wait_for_child(child: &mut Child) {
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    if child.id().is_some() {
        let _ = child.kill().await;
    }
}

async fn send_json<W>(writer: &mut W, message: &Value) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let serialized = serde_json::to_string(message)?;
    writer.write_all(serialized.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

/// Read response lines, collecting every message id seen, until `stop_id` is seen
/// (then a short grace read to catch any straggler) or the timeout elapses.
async fn collect_ids_until<R>(
    reader: &mut BufReader<R>,
    stop_id: &str,
    timeout: Duration,
) -> anyhow::Result<BTreeSet<String>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut seen = BTreeSet::new();
    let mut deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut line = String::new();
        let Ok(read_result) = tokio::time::timeout(remaining, reader.read_line(&mut line)).await
        else {
            break;
        };
        if read_result? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let id = match value.get("id") {
            Some(Value::String(id)) => Some(id.clone()),
            Some(Value::Number(id)) => Some(id.to_string()),
            _ => None,
        };
        if let Some(id) = id {
            seen.insert(id.clone());
            if id == stop_id {
                // Give any late (incorrectly-sent) response a brief window to arrive.
                deadline = tokio::time::Instant::now() + Duration::from_millis(300);
            }
        }
    }
    Ok(seen)
}

/// After a receiver reads `notifications/cancelled` for a request it is still
/// handling, it MUST NOT send any further message for that request: no progress
/// the tool emits after the cancellation, and no progress queued before it that
/// the transport has not yet accepted. Most of these tests drive the service
/// loop through a transport that records, in order, every message it reads and
/// every message it writes, and that can hold writes back.
#[cfg(not(feature = "local"))]
mod progress_after_cancel {
    use std::{
        sync::{Arc, Condvar, Mutex},
        time::Duration,
    };

    use rmcp::{
        ErrorData as McpError, Peer, RoleServer, ServerHandler, ServiceError,
        model::{
            CallToolRequestParams, CallToolResponse, CallToolResult, CancelledNotificationParam,
            ClientCapabilities, ClientJsonRpcMessage, ContentBlock, CustomNotification,
            Implementation, InitializeRequestParams, ProgressNotificationParam, ProgressToken,
            ProtocolVersion, ServerCapabilities, ServerConfig, ServerJsonRpcMessage,
            ServerNotification,
        },
        service::{
            NotificationContext, QuitReason, RequestContext, RunningService, serve_directly,
        },
        transport::{Transport, async_rw::AsyncRwTransport},
    };
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
        sync::{Notify, Semaphore, mpsc},
    };

    const WAIT: Duration = Duration::from_secs(10);
    /// Enough permits to let every write of a test through.
    const ALL_WRITES: usize = 1 << 20;
    /// How long the transport keeps a read cancellation from the service loop
    /// while it waits for a released write to happen. A write that happens ends
    /// the wait at once; with the fix none does, so the wait always runs out.
    const WINDOW: Duration = Duration::from_millis(500);

    /// What the server read and wrote, in order.
    #[derive(Debug, Clone)]
    enum Wire {
        Read(Value),
        Wrote(Value),
    }

    #[derive(Default)]
    struct Log {
        wire: Mutex<Vec<Wire>>,
        wrote: Condvar,
    }

    /// Records reads and writes. Each write takes a permit from `writes` before
    /// it is recorded, so a test with no permits holds every write back.
    struct RecordingTransport {
        incoming: mpsc::UnboundedReceiver<ClientJsonRpcMessage>,
        log: Arc<Log>,
        writes: Arc<Semaphore>,
        /// Every message the service loop hands to `send`, before it is written.
        dispatched: mpsc::UnboundedSender<Value>,
        /// When a cancellation has been read: release the held writes, and keep
        /// the cancellation from the service loop until a write happens or
        /// [`WINDOW`] runs out. The thread is blocked, not yielded, so the
        /// service loop cannot run meanwhile; spawned write tasks can.
        release_on_cancel: bool,
    }

    impl Transport<RoleServer> for RecordingTransport {
        type Error = std::io::Error;

        fn send(
            &mut self,
            item: ServerJsonRpcMessage,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
            let value = serde_json::to_value(&item).expect("serializable message");
            let _ = self.dispatched.send(value.clone());
            let log = self.log.clone();
            let writes = self.writes.clone();
            async move {
                writes.acquire().await.expect("semaphore open").forget();
                log.wire.lock().unwrap().push(Wire::Wrote(value));
                log.wrote.notify_all();
                Ok(())
            }
        }

        async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
            let message = self.incoming.recv().await?;
            let value = serde_json::to_value(&message).expect("serializable message");
            let is_cancel = value["method"] == "notifications/cancelled";
            let mut wire = self.log.wire.lock().unwrap();
            wire.push(Wire::Read(value));
            if is_cancel && self.release_on_cancel {
                let read_at = wire.len();
                self.writes.add_permits(ALL_WRITES);
                let _ = self
                    .log
                    .wrote
                    .wait_timeout_while(wire, WINDOW, |wire| wire.len() == read_at)
                    .unwrap();
            }
            Some(message)
        }

        async fn close(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[derive(Debug)]
    enum ToolEvent {
        Started(&'static str),
        /// What `notify_progress` returned to the tool.
        Notified(Result<(), ServiceError>),
        /// The tool returned; its response is on its way to the service loop.
        Returned,
    }

    /// The `Peer` and progress token a `retain_peer` tool kept.
    type Retained = (Peer<RoleServer>, ProgressToken);

    /// Tool names select the behavior:
    /// - `progress_after_cancel`: waits for the cancellation, then emits progress;
    /// - `custom_progress_after_cancel`: the same, as a `CustomNotification`;
    /// - `spawn_progress_after_cancel`: waits for the cancellation, emits progress
    ///   from a spawned task and returns at once;
    /// - `retain_peer`: hands its `Peer` and token to the test, waits for the
    ///   cancellation and returns;
    /// - `progress_then_wait`: emits progress, then waits for the cancellation;
    /// - `progress_then_complete`: emits progress, then completes;
    /// - `error_after_cancel`: waits for the cancellation, then returns an error;
    /// - `count`: waits for `go`, then emits progress 1, 2, 3 and completes;
    /// - `big`: completes with a large result;
    /// - anything else completes at once.
    #[derive(Clone)]
    struct ProgressServer {
        events: mpsc::UnboundedSender<ToolEvent>,
        cancelled: mpsc::UnboundedSender<CancelledNotificationParam>,
        go: Arc<Notify>,
        retained: Arc<Mutex<Option<Retained>>>,
    }

    /// Reports `Returned` when the tool's future ends.
    struct OnReturn(mpsc::UnboundedSender<ToolEvent>);

    impl Drop for OnReturn {
        fn drop(&mut self) {
            let _ = self.0.send(ToolEvent::Returned);
        }
    }

    impl ServerHandler for ProgressServer {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, McpError> {
            let _returned = OnReturn(self.events.clone());
            let token = context.meta.get_progress_token().expect("progress token");
            let progress = |value: f64| {
                context
                    .peer
                    .notify_progress(ProgressNotificationParam::new(token.clone(), value))
            };
            match request.name.as_ref() {
                "progress_after_cancel" => {
                    let _ = self
                        .events
                        .send(ToolEvent::Started("progress_after_cancel"));
                    context.ct.cancelled().await;
                    let _ = self.events.send(ToolEvent::Notified(progress(1.0).await));
                }
                "custom_progress_after_cancel" => {
                    let _ = self.events.send(ToolEvent::Started("custom"));
                    context.ct.cancelled().await;
                    let custom = CustomNotification::new(
                        "notifications/progress",
                        Some(json!({ "progressToken": token, "progress": 1 })),
                    );
                    let result = context
                        .peer
                        .send_notification(ServerNotification::CustomNotification(custom))
                        .await;
                    let _ = self.events.send(ToolEvent::Notified(result));
                }
                "spawn_progress_after_cancel" => {
                    let _ = self.events.send(ToolEvent::Started("spawn"));
                    context.ct.cancelled().await;
                    let peer = context.peer.clone();
                    let events = self.events.clone();
                    let token = token.clone();
                    tokio::spawn(async move {
                        let result = peer
                            .notify_progress(ProgressNotificationParam::new(token, 1.0))
                            .await;
                        let _ = events.send(ToolEvent::Notified(result));
                    });
                }
                "retain_peer" => {
                    *self.retained.lock().unwrap() = Some((context.peer.clone(), token.clone()));
                    let _ = self.events.send(ToolEvent::Started("retain_peer"));
                    context.ct.cancelled().await;
                }
                "progress_then_wait" => {
                    let _ = self.events.send(ToolEvent::Notified(progress(1.0).await));
                    context.ct.cancelled().await;
                }
                "progress_then_complete" => {
                    let _ = self.events.send(ToolEvent::Notified(progress(1.0).await));
                }
                "error_after_cancel" => {
                    let _ = self.events.send(ToolEvent::Started("error_after_cancel"));
                    context.ct.cancelled().await;
                    return Err(McpError::internal_error("late handler error", None));
                }
                "count" => {
                    let _ = self.events.send(ToolEvent::Started("count"));
                    self.go.notified().await;
                    for value in [1.0, 2.0, 3.0] {
                        let _ = self.events.send(ToolEvent::Notified(progress(value).await));
                    }
                }
                "big" => {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(
                        "x".repeat(256 * 1024),
                    )])
                    .into());
                }
                _ => {}
            }
            Ok(CallToolResult::success(vec![ContentBlock::text("done")]).into())
        }

        async fn on_cancelled(
            &self,
            notification: CancelledNotificationParam,
            _context: NotificationContext<RoleServer>,
        ) {
            let _ = self.cancelled.send(notification);
        }
    }

    fn peer_info() -> InitializeRequestParams {
        InitializeRequestParams::new(
            ClientCapabilities::default(),
            Implementation::new("progress-cancel-test-client", "0.0.0"),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
    }

    struct Tool {
        server: ProgressServer,
        events: mpsc::UnboundedReceiver<ToolEvent>,
        /// Signalled after the service loop has handled a cancellation.
        cancelled: mpsc::UnboundedReceiver<CancelledNotificationParam>,
    }

    fn tool() -> Tool {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (cancelled_tx, cancelled) = mpsc::unbounded_channel();
        Tool {
            server: ProgressServer {
                events: events_tx,
                cancelled: cancelled_tx,
                go: Arc::new(Notify::new()),
                retained: Arc::new(Mutex::new(None)),
            },
            events,
            cancelled,
        }
    }

    impl Tool {
        async fn event(&mut self) -> ToolEvent {
            tokio::time::timeout(WAIT, self.events.recv())
                .await
                .expect("tool event in time")
                .expect("tool event")
        }

        /// The next event other than `Returned`.
        async fn step(&mut self) -> ToolEvent {
            loop {
                match self.event().await {
                    ToolEvent::Returned => {}
                    event => return event,
                }
            }
        }

        async fn notified(&mut self) -> Result<(), ServiceError> {
            match self.step().await {
                ToolEvent::Notified(result) => result,
                event => panic!("expected the tool's progress result, got {event:?}"),
            }
        }

        async fn returned(&mut self) {
            while !matches!(self.event().await, ToolEvent::Returned) {}
        }

        async fn cancel_handled(&mut self) -> CancelledNotificationParam {
            tokio::time::timeout(WAIT, self.cancelled.recv())
                .await
                .expect("cancellation handled in time")
                .expect("cancellation handled")
        }
    }

    struct Harness {
        tool: Tool,
        to_server: Option<mpsc::UnboundedSender<ClientJsonRpcMessage>>,
        log: Arc<Log>,
        writes: Arc<Semaphore>,
        dispatched: mpsc::UnboundedReceiver<Value>,
        server: RunningService<RoleServer, ProgressServer>,
    }

    /// `hold_writes`: every write waits until the test releases it.
    fn start(hold_writes: bool, release_on_cancel: bool) -> Harness {
        let tool = tool();
        let (to_server, incoming) = mpsc::unbounded_channel();
        let (dispatched_tx, dispatched) = mpsc::unbounded_channel();
        let log = Arc::new(Log::default());
        let writes = Arc::new(Semaphore::new(if hold_writes { 0 } else { ALL_WRITES }));
        let server = serve_directly::<RoleServer, _, _, _, _>(
            tool.server.clone(),
            RecordingTransport {
                incoming,
                log: log.clone(),
                writes: writes.clone(),
                dispatched: dispatched_tx,
                release_on_cancel,
            },
            Some(peer_info()),
        );
        Harness {
            tool,
            to_server: Some(to_server),
            log,
            writes,
            dispatched,
            server,
        }
    }

    fn call(id: u64, tool: &str, token: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": {}, "_meta": { "progressToken": token } }
        })
    }

    fn cancel(id: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "user stopped it" }
        })
    }

    fn ping(id: u64) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "ping" })
    }

    impl Harness {
        fn send(&self, message: Value) {
            self.to_server
                .as_ref()
                .expect("input open")
                .send(serde_json::from_value(message).expect("valid client message"))
                .expect("server is running");
        }

        fn call(&self, id: u64, tool: &str, token: &str) {
            self.send(call(id, tool, token));
        }

        fn cancel(&self, id: Value) {
            self.send(cancel(id));
        }

        /// Waits until the service loop hands a message matching `matches` to
        /// the transport.
        async fn dispatched(&mut self, matches: impl Fn(&Value) -> bool) {
            tokio::time::timeout(WAIT, async {
                while let Some(value) = self.dispatched.recv().await {
                    if matches(&value) {
                        return;
                    }
                }
                panic!("transport dropped");
            })
            .await
            .expect("message dispatched in time");
        }

        async fn written(&self, matches: impl Fn(&Value) -> bool) {
            tokio::time::timeout(WAIT, async {
                while !self.writes().iter().any(&matches) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("message written in time");
        }

        /// Sends a ping and waits until its response is written.
        async fn ping(&self, id: u64) {
            self.send(ping(id));
            self.written(|value| value["id"] == id).await;
        }

        fn writes(&self) -> Vec<Value> {
            self.log
                .wire
                .lock()
                .unwrap()
                .iter()
                .filter_map(|wire| match wire {
                    Wire::Wrote(value) => Some(value.clone()),
                    Wire::Read(_) => None,
                })
                .collect()
        }

        fn writes_for(&self, id: u64, token: &str) -> Vec<Value> {
            self.writes()
                .into_iter()
                .filter(|value| for_request(value, id, token))
                .collect()
        }

        /// The writes after the server read the cancellation of `id`.
        fn writes_after_cancel(&self, id: &Value) -> Vec<Value> {
            let wire = self.log.wire.lock().unwrap();
            let read = wire
                .iter()
                .position(|wire| {
                    matches!(wire, Wire::Read(value)
                        if value["method"] == "notifications/cancelled"
                            && value["params"]["requestId"] == *id)
                })
                .expect("cancellation was read");
            wire[read..]
                .iter()
                .filter_map(|wire| match wire {
                    Wire::Wrote(value) => Some(value.clone()),
                    Wire::Read(_) => None,
                })
                .collect()
        }
    }

    /// A message for the request with this id or progress token.
    fn for_request(value: &Value, id: u64, token: &str) -> bool {
        value["id"] == id || value["params"]["progressToken"] == token
    }

    fn is_progress(value: &Value, token: &str) -> bool {
        value["method"] == "notifications/progress" && value["params"]["progressToken"] == token
    }

    fn assert_cancelled(result: Result<(), ServiceError>) {
        assert!(
            matches!(
                &result,
                Err(ServiceError::Cancelled { reason: Some(reason) }) if reason == "user stopped it"
            ),
            "dropped progress must report the peer's cancellation, got {result:?}"
        );
    }

    /// In progress when the cancellation is read; the tool emits progress after
    /// it: nothing is written for the request, and the tool is told why.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn progress_emitted_after_cancel_is_not_written() {
        let mut h = start(false, false);
        h.call(1, "progress_after_cancel", "t1");
        assert!(matches!(h.tool.step().await, ToolEvent::Started(_)));
        h.cancel(json!(1));
        assert_cancelled(h.tool.notified().await);
        h.ping(2).await;
        let late: Vec<_> = h
            .writes_after_cancel(&json!(1))
            .into_iter()
            .filter(|value| for_request(value, 1, "t1"))
            .collect();
        assert!(late.is_empty(), "written after the cancellation: {late:?}");
    }

    /// As above, with the progress built as a `CustomNotification` that is a
    /// `notifications/progress` on the wire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn custom_progress_emitted_after_cancel_is_not_written() {
        let mut h = start(false, false);
        h.call(1, "custom_progress_after_cancel", "t1");
        assert!(matches!(h.tool.step().await, ToolEvent::Started(_)));
        h.cancel(json!(1));
        assert_cancelled(h.tool.notified().await);
        h.ping(2).await;
        let written = h.writes_for(1, "t1");
        assert!(
            written.is_empty(),
            "written for the cancelled request: {written:?}"
        );
    }

    /// In progress when the cancellation is read; the tool emits progress from
    /// a spawned task and returns, so the progress and the (dropped) response
    /// reach the service loop in either order: the progress is not written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn progress_racing_the_dropped_response_is_not_written() {
        let mut h = start(false, false);
        h.call(1, "spawn_progress_after_cancel", "t1");
        assert!(matches!(h.tool.step().await, ToolEvent::Started(_)));
        h.cancel(json!(1));
        assert_cancelled(h.tool.notified().await);
        h.ping(2).await;
        let written = h.writes_for(1, "t1");
        assert!(
            written.is_empty(),
            "written for the cancelled request: {written:?}"
        );
    }

    /// In progress when the cancellation is read; after the tool returned and
    /// its response was dropped, progress for the request is sent through a
    /// `Peer` the tool kept: it is not written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn progress_through_a_retained_peer_after_the_response_is_not_written() {
        let mut h = start(false, false);
        h.call(1, "retain_peer", "t1");
        assert!(matches!(h.tool.step().await, ToolEvent::Started(_)));
        h.cancel(json!(1));
        h.tool.cancel_handled().await;
        h.tool.returned().await;
        // Let the service loop take the dropped response first.
        h.ping(2).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.ping(3).await;
        let (peer, token) = h.tool.server.retained.lock().unwrap().take().expect("peer");
        assert_cancelled(
            peer.notify_progress(ProgressNotificationParam::new(token, 2.0))
                .await,
        );
        h.ping(4).await;
        let written = h.writes_for(1, "t1");
        assert!(
            written.is_empty(),
            "written for the cancelled request: {written:?}"
        );
    }

    /// In progress when the cancellation is read; a progress notification was
    /// dispatched before it and is still held back when the cancellation is
    /// handled: it is never written, and the tool is released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn progress_queued_before_cancel_is_not_written() {
        let mut h = start(true, false);
        h.call(1, "progress_then_wait", "t1");
        h.dispatched(|value| is_progress(value, "t1")).await;
        h.cancel(json!(1));
        h.tool.cancel_handled().await;
        h.writes.add_permits(ALL_WRITES);
        assert_cancelled(h.tool.notified().await);
        h.ping(2).await;
        let written = h.writes_for(1, "t1");
        assert!(
            written.is_empty(),
            "written for the cancelled request: {written:?}"
        );
    }

    /// In progress when the cancellation is read; a progress notification was
    /// dispatched before it, and the held writes are released after the
    /// cancellation is read but before the service loop handles it: it is not
    /// written in that window or later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn progress_queued_before_cancel_is_not_written_while_cancel_is_handled() {
        let mut h = start(true, true);
        h.call(1, "progress_then_wait", "t1");
        h.dispatched(|value| is_progress(value, "t1")).await;
        h.cancel(json!(1));
        h.tool.cancel_handled().await;
        assert_cancelled(h.tool.notified().await);
        h.ping(2).await;
        let written = h.writes_for(1, "t1");
        assert!(
            written.is_empty(),
            "written for the cancelled request: {written:?}"
        );
    }

    /// The real stdio transport, `AsyncRwTransport`, with its output in a
    /// 64-byte pipe the test reads. It reports when the first poll of a
    /// progress write returns `Pending`: the write is then either waiting for
    /// the writer, or accepted and partly flushed.
    struct LatchedTransport {
        inner: AsyncRwTransport<RoleServer, DuplexStream, DuplexStream>,
        progress_pending: mpsc::UnboundedSender<()>,
    }

    impl Transport<RoleServer> for LatchedTransport {
        type Error = std::io::Error;

        fn send(
            &mut self,
            item: ServerJsonRpcMessage,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
            let value = serde_json::to_value(&item).expect("serializable message");
            let mut latch = (value["method"] == "notifications/progress")
                .then(|| self.progress_pending.clone());
            let mut send = Box::pin(self.inner.send(item));
            std::future::poll_fn(move |cx| {
                let poll = send.as_mut().poll(cx);
                if let Some(latch) = latch.take()
                    && poll.is_pending()
                {
                    let _ = latch.send(());
                }
                poll
            })
        }

        fn receive(&mut self) -> impl Future<Output = Option<ClientJsonRpcMessage>> + Send {
            self.inner.receive()
        }

        fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
            self.inner.close()
        }
    }

    struct Stdio {
        tool: Tool,
        client_in: DuplexStream,
        client_out: BufReader<DuplexStream>,
        progress_pending: mpsc::UnboundedReceiver<()>,
        _server: RunningService<RoleServer, ProgressServer>,
    }

    fn stdio() -> Stdio {
        let tool = tool();
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(64);
        let (latch, progress_pending) = mpsc::unbounded_channel();
        let server = serve_directly::<RoleServer, _, _, _, _>(
            tool.server.clone(),
            LatchedTransport {
                inner: AsyncRwTransport::new_server(server_in, server_out),
                progress_pending: latch,
            },
            Some(peer_info()),
        );
        Stdio {
            tool,
            client_in,
            client_out: BufReader::new(client_out),
            progress_pending,
            _server: server,
        }
    }

    impl Stdio {
        async fn send(&mut self, message: Value) {
            let mut line = serde_json::to_vec(&message).unwrap();
            line.push(b'\n');
            self.client_in.write_all(&line).await.unwrap();
        }

        async fn progress_pending(&mut self) {
            tokio::time::timeout(WAIT, self.progress_pending.recv())
                .await
                .expect("progress write pending in time")
                .expect("transport alive");
        }

        /// Reads whole messages, the first starting with `prefix`, up to the
        /// response with this id.
        async fn read_until_id(&mut self, prefix: Vec<u8>, id: u64) -> Vec<Value> {
            let mut lines = Vec::new();
            let mut started = String::from_utf8(prefix).unwrap();
            tokio::time::timeout(WAIT, async {
                loop {
                    let mut line = std::mem::take(&mut started);
                    self.client_out.read_line(&mut line).await.unwrap();
                    let value: Value = serde_json::from_str(&line).expect("a whole message");
                    let done = value["id"] == id;
                    lines.push(value);
                    if done {
                        return;
                    }
                }
            })
            .await
            .expect("response read in time");
            lines
        }
    }

    /// Over the stdio transport: another request's response fills the output
    /// and keeps the writer. The cancelled request's progress write has been
    /// polled and is waiting for the writer when the cancellation is sent, so
    /// the transport has not accepted it: it is never written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn progress_waiting_for_a_busy_writer_is_not_written() {
        let mut io = stdio();
        io.send(call(2, "big", "t2")).await;
        // The response has started and fills the output: the writer is busy.
        let mut first = Vec::new();
        tokio::time::timeout(WAIT, io.client_out.read_until(b'"', &mut first))
            .await
            .expect("response started in time")
            .unwrap();
        io.send(call(1, "progress_then_wait", "t1")).await;
        io.progress_pending().await;
        io.send(cancel(json!(1))).await;
        io.tool.cancel_handled().await;
        io.send(ping(3)).await;
        let lines = io.read_until_id(first, 3).await;
        assert!(lines.iter().any(|value| value["id"] == 2), "{lines:?}");
        assert!(
            !lines.iter().any(|value| for_request(value, 1, "t1")),
            "written for the cancelled request: {lines:?}"
        );
        assert_cancelled(io.tool.notified().await);
    }

    /// Over the stdio transport, the other side of the guarantee: the progress
    /// frame (longer than the 64-byte pipe) was accepted by the transport and
    /// partly written before the cancellation was sent. It counts as sent: its
    /// rest still reaches the peer, as one whole message, although the tool is
    /// told its send was abandoned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn progress_accepted_before_cancel_still_reaches_the_peer_whole() {
        let mut io = stdio();
        io.send(call(1, "progress_then_wait", "t1")).await;
        io.progress_pending().await;
        io.send(cancel(json!(1))).await;
        io.tool.cancel_handled().await;
        io.send(ping(3)).await;
        let lines = io.read_until_id(Vec::new(), 3).await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(is_progress(&lines[0], "t1"), "{lines:?}");
        assert_eq!(lines[1]["id"], 3, "{lines:?}");
        assert_cancelled(io.tool.notified().await);
    }

    /// The response was received before the cancellation was read, and is held
    /// back when the cancellation is handled: it is written exactly once, and
    /// nothing for the request follows it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn response_received_before_cancel_is_written_once() {
        let mut h = start(true, false);
        h.call(1, "complete", "t1");
        h.dispatched(|value| value["id"] == 1).await;
        h.cancel(json!(1));
        h.tool.cancel_handled().await;
        h.writes.add_permits(ALL_WRITES);
        h.ping(2).await;
        let written = h.writes_for(1, "t1");
        assert_eq!(written.len(), 1, "{written:?}");
        assert!(written[0]["result"].is_object(), "{written:?}");
    }

    /// In progress when the cancellation is read; the tool returns an error
    /// after it: no error response is written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn error_after_cancel_is_not_written() {
        let mut h = start(false, false);
        h.call(1, "error_after_cancel", "t1");
        assert!(matches!(h.tool.step().await, ToolEvent::Started(_)));
        h.cancel(json!(1));
        h.tool.cancel_handled().await;
        h.tool.returned().await;
        h.ping(2).await;
        // The error response reaches the service loop on another channel than
        // the ping, and a dropped response leaves no trace a test can wait for;
        // give it time to be (wrongly) written.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let written = h.writes_for(1, "t1");
        assert!(
            written.is_empty(),
            "written for the cancelled request: {written:?}"
        );
    }

    /// Two requests in progress, one cancelled: the other's progress and
    /// response are written as before, in order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn other_request_progress_and_response_are_unchanged() {
        let mut h = start(false, false);
        h.call(1, "progress_after_cancel", "t1");
        assert!(matches!(h.tool.step().await, ToolEvent::Started(_)));
        h.call(2, "count", "t2");
        assert!(matches!(h.tool.step().await, ToolEvent::Started("count")));
        h.cancel(json!(1));
        h.tool.cancel_handled().await;
        assert_cancelled(h.tool.notified().await);
        h.tool.server.go.notify_one();
        for _ in 0..3 {
            h.tool.notified().await.expect("progress of a live request");
        }
        h.written(|value| value["id"] == 2).await;
        let second = h.writes_for(2, "t2");
        let progress: Vec<_> = second
            .iter()
            .filter(|value| is_progress(value, "t2"))
            .map(|value| value["params"]["progress"].as_f64().unwrap())
            .collect();
        assert_eq!(progress, vec![1.0, 2.0, 3.0], "{second:?}");
        assert_eq!(second.len(), 4, "{second:?}");
        assert!(second[3]["result"].is_object(), "response last: {second:?}");
        let first = h.writes_for(1, "t1");
        assert!(
            first.is_empty(),
            "written for the cancelled request: {first:?}"
        );
    }

    /// Two requests that name the same progress token (which the protocol
    /// forbids), one cancelled: progress for the token is no longer written,
    /// since it cannot be told apart; the other request is still answered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shared_token_progress_is_not_written_after_a_cancel() {
        let mut h = start(false, false);
        h.call(1, "count", "shared");
        assert!(matches!(h.tool.step().await, ToolEvent::Started("count")));
        h.call(2, "progress_after_cancel", "shared");
        assert!(matches!(h.tool.step().await, ToolEvent::Started(_)));
        h.cancel(json!(2));
        h.tool.cancel_handled().await;
        assert_cancelled(h.tool.notified().await);
        h.tool.server.go.notify_one();
        for _ in 0..3 {
            assert_cancelled(h.tool.notified().await);
        }
        h.written(|value| value["id"] == 1).await;
        let progress: Vec<_> = h
            .writes()
            .into_iter()
            .filter(|value| is_progress(value, "shared"))
            .collect();
        assert!(progress.is_empty(), "{progress:?}");
        assert!(h.writes_for(2, "-").is_empty());
    }

    /// A cancellation of an unknown request and of a completed one: neither is
    /// answered, and the completed request's response is written once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_of_unknown_or_completed_request_writes_nothing() {
        let mut h = start(false, false);
        h.call(1, "complete", "t1");
        h.written(|value| value["id"] == 1).await;
        h.cancel(json!("unknown"));
        h.tool.cancel_handled().await;
        h.cancel(json!(1));
        h.tool.cancel_handled().await;
        h.ping(3).await;
        let after = h.writes_after_cancel(&json!("unknown"));
        assert_eq!(after.len(), 1, "only the ping is answered: {after:?}");
        assert_eq!(after[0]["id"], 3, "{after:?}");
        assert_eq!(h.writes_for(1, "t1").len(), 1);
    }

    /// Input closes while progress of a request that was never cancelled is
    /// held back: the shutdown drain still writes it, then the response.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_drain_writes_progress_of_a_live_request() {
        let mut h = start(true, false);
        h.call(1, "progress_then_complete", "t1");
        h.dispatched(|value| is_progress(value, "t1")).await;
        h.to_server = None;
        h.writes.add_permits(ALL_WRITES);
        h.tool.notified().await.expect("progress of a live request");
        let quit = tokio::time::timeout(WAIT, h.server.waiting())
            .await
            .expect("server stops in time")
            .expect("server stops");
        assert!(matches!(quit, QuitReason::Closed), "{quit:?}");
        let written: Vec<_> = h
            .log
            .wire
            .lock()
            .unwrap()
            .iter()
            .filter_map(|wire| match wire {
                Wire::Wrote(value) => Some(value.clone()),
                Wire::Read(_) => None,
            })
            .collect();
        assert_eq!(written.len(), 2, "{written:?}");
        assert!(is_progress(&written[0], "t1"), "{written:?}");
        assert_eq!(written[1]["id"], 1, "{written:?}");
    }
}

/// The same rule for a client: a cancelled server-to-client request gets no
/// progress after the cancellation.
#[cfg(all(feature = "client", not(feature = "local")))]
mod client_progress_after_cancel {
    use std::time::Duration;

    use rmcp::{
        ClientHandler, RoleClient, ServiceError,
        model::{
            ClientJsonRpcMessage, ElicitRequestParams, ElicitResult, ElicitationAction,
            ProgressNotificationParam, ServerJsonRpcMessage,
        },
        service::{RequestContext, serve_directly},
        transport::Transport,
    };
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    const WAIT: Duration = Duration::from_secs(10);

    struct Channels {
        incoming: mpsc::UnboundedReceiver<ServerJsonRpcMessage>,
        outgoing: mpsc::UnboundedSender<ClientJsonRpcMessage>,
    }

    impl Transport<RoleClient> for Channels {
        type Error = std::io::Error;

        fn send(
            &mut self,
            item: ClientJsonRpcMessage,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
            let outgoing = self.outgoing.clone();
            async move {
                outgoing.send(item).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "test receiver closed")
                })
            }
        }

        async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
            self.incoming.recv().await
        }

        async fn close(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct ProgressAfterCancelClient {
        events: mpsc::UnboundedSender<Option<Result<(), ServiceError>>>,
    }

    impl ClientHandler for ProgressAfterCancelClient {
        async fn create_elicitation(
            &self,
            _request: ElicitRequestParams,
            context: RequestContext<RoleClient>,
        ) -> Result<ElicitResult, rmcp::ErrorData> {
            let token = context.meta.get_progress_token().expect("progress token");
            let _ = self.events.send(None);
            context.ct.cancelled().await;
            let result = context
                .peer
                .notify_progress(ProgressNotificationParam::new(token, 1.0))
                .await;
            let _ = self.events.send(Some(result));
            Ok(ElicitResult::new(ElicitationAction::Decline))
        }
    }

    fn message(value: Value) -> ServerJsonRpcMessage {
        serde_json::from_value(value).expect("valid server message")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn client_progress_emitted_after_cancel_is_not_written() {
        let (to_client, incoming) = mpsc::unbounded_channel();
        let (outgoing, mut from_client) = mpsc::unbounded_channel();
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let _client = serve_directly::<RoleClient, _, _, _, _>(
            ProgressAfterCancelClient { events: events_tx },
            Channels { incoming, outgoing },
            None,
        );
        to_client
            .send(message(json!({
                "jsonrpc": "2.0",
                "id": "e1",
                "method": "elicitation/create",
                "params": {
                    "message": "Continue?",
                    "requestedSchema": { "type": "object", "properties": {} },
                    "_meta": { "progressToken": "c1" }
                }
            })))
            .unwrap();
        let started = tokio::time::timeout(WAIT, events.recv()).await.unwrap();
        assert!(matches!(started, Some(None)));
        to_client
            .send(message(json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": "e1", "reason": "user stopped it" }
            })))
            .unwrap();
        let notified = tokio::time::timeout(WAIT, events.recv()).await.unwrap();
        assert!(
            matches!(
                &notified,
                Some(Some(Err(ServiceError::Cancelled { reason: Some(reason) })))
                    if reason == "user stopped it"
            ),
            "{notified:?}"
        );
        to_client
            .send(message(
                json!({ "jsonrpc": "2.0", "id": "p1", "method": "ping" }),
            ))
            .unwrap();
        let mut written = Vec::new();
        tokio::time::timeout(WAIT, async {
            while let Some(message) = from_client.recv().await {
                let value = serde_json::to_value(&message).unwrap();
                let done = value["id"] == "p1";
                written.push(value);
                if done {
                    return;
                }
            }
        })
        .await
        .expect("ping answered in time");
        assert!(
            !written
                .iter()
                .any(|value| value["id"] == "e1" || value["params"]["progressToken"] == "c1"),
            "written for the cancelled request: {written:?}"
        );
    }
}
