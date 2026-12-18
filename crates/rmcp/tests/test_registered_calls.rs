#![cfg(all(
    feature = "client",
    feature = "server",
    not(feature = "local"),
    feature = "transport-async-rw"
))]
//! Registered middleware must run on ordinary SDK calls, including each MRTR round.
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData, Peer, RoleClient, RoleServer, ServerHandler,
    ServiceError, ServiceExt,
    extension::{Client, Extension, Middleware, MiddlewareFuture, Next, ReceiveContext, Server},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientNotification, ClientRequest,
        InputRequiredResult, JsonObject, ProtocolVersion, RequestId, ServerCapabilities,
        ServerConfig, ServerResult,
    },
    service::RequestContext,
};
use tokio::sync::{mpsc, oneshot};

const ID: &str = "example.org/approval";
const STATE: &str = "opaque:1.2/3==";

#[derive(Default)]
struct Counts {
    sends: AtomicUsize,
    received: Mutex<Vec<RequestId>>,
    executions: AtomicUsize,
    notifications: AtomicUsize,
}

struct Gate(Arc<Counts>);

impl Middleware<RoleServer> for Gate {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        ctx: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        if let ClientRequest::CallToolRequest(call) = &request {
            self.0.received.lock().unwrap().push(ctx.id.clone());
            if call.params.request_state.is_none() {
                let challenge = InputRequiredResult::from_request_state(STATE);
                return Box::pin(async move { Ok(ServerResult::InputRequiredResult(challenge)) });
            }
        }
        next.run(request)
    }
}

struct Tool(Arc<Counts>);

impl ServerHandler for Tool {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.0.executions.fetch_add(1, SeqCst);
        assert_eq!(params.request_state.as_deref(), Some(STATE));
        assert!(params.input_responses.is_none());
        Ok(CallToolResult::success(Vec::new()).into())
    }
}

struct Approval(Arc<Counts>, mpsc::UnboundedSender<oneshot::Sender<bool>>);

impl Middleware<RoleClient> for Approval {
    fn send<'a>(
        &'a self,
        request: ClientRequest,
        _: &'a Peer<RoleClient>,
        next: Next<'a, ClientRequest, ServerResult, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ServiceError>> {
        Box::pin(async move {
            if matches!(request, ClientRequest::CallToolRequest(_)) {
                self.0.sends.fetch_add(1, SeqCst);
            }
            let reply = next.run(request).await?;
            if let ServerResult::InputRequiredResult(input) = &reply {
                assert_eq!(input.request_state.as_deref(), Some(STATE));
                assert!(input.input_requests.is_none());
                let (tx, rx) = oneshot::channel();
                self.1.send(tx).unwrap();
                if !rx.await.unwrap_or(false) {
                    return Err(ServiceError::Cancelled { reason: None });
                }
            }
            Ok(reply)
        })
    }

    fn notify<'a>(
        &'a self,
        message: ClientNotification,
        _: &'a Peer<RoleClient>,
        next: Next<'a, ClientNotification, (), ServiceError>,
    ) -> MiddlewareFuture<'a, Result<(), ServiceError>> {
        if matches!(message, ClientNotification::RootsListChangedNotification(_)) {
            self.0.notifications.fetch_add(1, SeqCst);
        }
        next.run(message)
    }
}

#[tokio::test]
async fn ordinary_calls_run_registered_middleware_once_per_round() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), run()).await?
}

async fn run() -> anyhow::Result<()> {
    let counts = Arc::new(Counts::default());
    let (tx, mut decisions) = mpsc::unbounded_channel();
    let mut server = Server::new(Tool(counts.clone()));
    server.register(Extension::new(ID, JsonObject::new()).layer(Gate(counts.clone())))?;
    let mut client = Client::new(());
    client.register(Extension::new(ID, JsonObject::new()).layer(Approval(counts.clone(), tx)))?;
    let client = client.build()?;
    let (a, b) = tokio::io::duplex(8192);
    let server = tokio::spawn(server.build()?.serve(a));
    // A boxed service must retain its registered outbound stack.
    let client = client
        .into_dyn()
        .serve_with_lifecycle(
            b,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    for (attempt, allow) in [(1, None), (2, Some(false)), (3, Some(true))] {
        let mut call = Box::pin(client.call_tool(CallToolRequestParams::new("example")));
        let decision = tokio::select! {
            decision = decisions.recv() => decision.unwrap(),
            result = &mut call => panic!("returned before approval: {result:?}"),
        };
        assert_eq!(counts.sends.load(SeqCst), attempt);
        assert_eq!(counts.received.lock().unwrap().len(), attempt);
        assert_eq!(counts.executions.load(SeqCst), 0);

        let Some(allow) = allow else {
            drop(call);
            assert_eq!(decision.send(true), Err(true));
            continue;
        };
        decision.send(allow).unwrap();
        if allow {
            call.await?;
        } else {
            assert!(matches!(call.await, Err(ServiceError::Cancelled { .. })));
        }
    }
    assert_eq!(counts.sends.load(SeqCst), 4);
    assert_eq!(counts.executions.load(SeqCst), 1);
    {
        let ids = counts.received.lock().unwrap();
        assert_eq!(ids.len(), 4);
        assert_ne!(ids[2], ids[3], "the retry needs a fresh request ID");
    }

    client.notify_roots_list_changed().await?;
    assert_eq!(counts.notifications.load(SeqCst), 1);
    let notice = ClientNotification::RootsListChangedNotification(Default::default());
    client.peer().clone().send_notification(notice).await?;
    assert_eq!(counts.notifications.load(SeqCst), 2);
    let server = server.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
