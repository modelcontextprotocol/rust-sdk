#![cfg(all(
    feature = "client",
    feature = "server",
    not(feature = "local"),
    feature = "transport-async-rw"
))]
//! A third-party extension gates a continuation without changing the core result union.
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData, Peer, RoleClient, RoleServer, ServerHandler,
    ServiceError, ServiceExt,
    extension::{
        Client, Middleware, MiddlewareFuture, Next, ReceiveContext, Server as ServerBuilder, Stack,
    },
    model::{
        CallToolRequest, CallToolRequestParams, CallToolResponse, CallToolResult, ClientRequest,
        GetMeta, InputRequiredResult, MetaObject, ProtocolVersion, RequestMetaObject,
        ServerCapabilities, ServerConfig, ServerResult,
    },
    service::{PeerRequestOptions, RequestContext},
};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

const KEY: &str = "example.org/gate";
const OTHER: &str = "other.example/trace";
const STATE: &str = "opaque:1.2/3==";

struct Gate;
impl Middleware<RoleServer> for Gate {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        _: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        if let ClientRequest::CallToolRequest(call) = &request {
            assert_eq!(request.get_meta().get(KEY), Some(&json!("runtime")));
            assert_eq!(
                request.get_meta().get(OTHER),
                Some(&json!({"nested":[1,2]}))
            );
            assert!(request.get_meta().get("remove").is_none());
            if call.params.request_state.is_none() {
                let mut meta = MetaObject::new();
                meta.insert(KEY.into(), json!({"needsApproval":true}));
                meta.insert(OTHER.into(), json!({"nested":"kept"}));
                let result = InputRequiredResult::from_request_state(STATE).with_meta(meta);
                return Box::pin(async move { Ok(ServerResult::InputRequiredResult(result)) });
            }
        }
        next.run(request)
    }
}

struct Server(Arc<AtomicUsize>);
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(params.request_state.as_deref(), Some(STATE));
        assert!(params.input_responses.is_none());
        Ok(CallToolResult::success(Vec::new()).into())
    }
}

// An independently owned asynchronous decision must finish before the
// application sees the state. Dropping the pending future drops the receiver.
struct Approval(mpsc::UnboundedSender<oneshot::Sender<bool>>);
impl Middleware<RoleClient> for Approval {
    fn send<'a>(
        &'a self,
        mut request: ClientRequest,
        _: &'a Peer<RoleClient>,
        next: Next<'a, ClientRequest, ServerResult, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ServiceError>> {
        Box::pin(async move {
            assert_eq!(request.get_meta_mut().remove("remove"), Some(json!(true)));
            let mut result = next.run(request).await?;
            if let ServerResult::InputRequiredResult(input) = &mut result {
                let meta = input.meta.as_mut().unwrap();
                assert_eq!(meta.remove(KEY), Some(json!({"needsApproval":true})));
                let (tx, rx) = oneshot::channel();
                self.0.send(tx).unwrap();
                if !rx.await.unwrap_or(false) {
                    return Err(ServiceError::Cancelled { reason: None });
                }
            }
            Ok(result)
        })
    }
}

fn tool_request(state: Option<String>) -> ClientRequest {
    let mut params = CallToolRequestParams::new("example");
    params.request_state = state;
    let mut meta = RequestMetaObject::new();
    meta.insert(KEY.into(), json!("stale"));
    meta.insert(OTHER.into(), json!({"nested":[1,2]}));
    meta.insert("remove".into(), json!(true));
    params.meta = Some(meta);
    let mut request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
    request.get_meta_mut().insert(KEY.into(), json!("runtime"));
    request
}

async fn drive(
    stack: &Stack<RoleClient>,
    peer: &Peer<RoleClient>,
    sent: &AtomicUsize,
) -> Result<(), ServiceError> {
    let mut state = None;
    for _ in 0..2 {
        let request = tool_request(state.take());
        let reply = stack
            .send_with(peer, request, |req| async move {
                sent.fetch_add(1, Ordering::SeqCst);
                let options = PeerRequestOptions::with_timeout(Duration::from_secs(3));
                peer.send_request_with_option(req, options)
                    .await?
                    .await_response()
                    .await
            })
            .await?;
        match reply {
            ServerResult::CallToolResult(_) => return Ok(()),
            ServerResult::InputRequiredResult(input) => {
                assert!(input.input_requests.is_none());
                let meta = input.meta.unwrap();
                assert!(meta.get(KEY).is_none());
                assert_eq!(meta.get(OTHER), Some(&json!({"nested":"kept"})));
                state = input.request_state;
            }
            _ => return Err(ServiceError::UnexpectedResponse),
        }
    }
    Err(ServiceError::UnexpectedResponse)
}

#[tokio::test]
async fn async_layer_gates_every_round() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), run()).await?
}

async fn run() -> anyhow::Result<()> {
    let dispatches = Arc::new(AtomicUsize::new(0));
    let sent = AtomicUsize::new(0);
    let (tx, mut decisions) = mpsc::unbounded_channel();
    let mut server = ServerBuilder::new(Server(dispatches.clone()));
    server.layer(Gate);
    let mut client = Client::new(());
    client.layer(Approval(tx));
    let client = client.build()?;
    let stack = client.stack().clone();
    let (a, b) = tokio::io::duplex(8192);
    let server = tokio::spawn(server.build()?.serve(a));
    let client = client
        .serve_with_lifecycle(
            b,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    let mut abandoned = Box::pin(drive(&stack, client.peer(), &sent));
    let tx = tokio::select! {
        decision=decisions.recv()=>decision.unwrap(),
        result=&mut abandoned=>panic!("returned before approval: {result:?}")
    };
    let server = server.await??;
    drop(abandoned);
    assert_eq!(tx.send(true), Err(true));
    assert_eq!(sent.load(Ordering::SeqCst), 1);
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);

    for (allow, sent_before_decision) in [(false, 2), (true, 3)] {
        let (result, ()) = tokio::join!(drive(&stack, client.peer(), &sent), async {
            let decision = decisions.recv().await.unwrap();
            assert_eq!(sent.load(Ordering::SeqCst), sent_before_decision);
            assert_eq!(dispatches.load(Ordering::SeqCst), 0);
            decision.send(allow).unwrap();
        });
        if allow {
            result?
        } else {
            assert!(matches!(result, Err(ServiceError::Cancelled { .. })));
        }
    }
    assert_eq!(sent.load(Ordering::SeqCst), 4);
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);

    check_unknown_input(client.peer()).await?;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

fn unknown_input() -> ServerResult {
    serde_json::from_value(json!({
        "resultType":"input_required",
        "requestState":STATE,
        "inputRequests":{"additional":{
            "method":"elicitation/create",
            "params":{"mode":"native_verification","message":"Confirm the operation"}
        }},
        "_meta":{"other.example/trace":{"nested":[1,2]}}
    }))
    .unwrap()
}

enum Replace {
    Fabricate,
    Alter,
}
impl Middleware<RoleClient> for Replace {
    fn send<'a>(
        &'a self,
        request: ClientRequest,
        _: &'a Peer<RoleClient>,
        next: Next<'a, ClientRequest, ServerResult, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ServiceError>> {
        Box::pin(async move {
            if matches!(self, Self::Fabricate) {
                return Ok(unknown_input());
            }
            let mut result = next.run(request).await?;
            if let ServerResult::CustomResult(custom) = &mut result {
                custom.0["requestState"] = json!("changed");
            }
            Ok(result)
        })
    }
}

async fn check_unknown_input(peer: &Peer<RoleClient>) -> anyhow::Result<()> {
    let (tx, _) = mpsc::unbounded_channel();
    let mut client = Client::new(());
    client.layer(Approval(tx));
    let client = client.build()?;
    let stack = client.stack();
    let original = unknown_input();
    assert!(matches!(original, ServerResult::CustomResult(_)));
    let reply = stack
        .send_with(peer, tool_request(None), |_| async { Ok(original.clone()) })
        .await?;
    assert_eq!(
        serde_json::to_value(reply)?,
        serde_json::to_value(original)?
    );

    for mode in [Replace::Fabricate, Replace::Alter] {
        let mut client = Client::new(());
        client.layer(mode);
        let client = client.build()?;
        let stack = client.stack();
        let result = stack
            .send_with(peer, tool_request(None), |_| async { Ok(unknown_input()) })
            .await;
        assert!(matches!(result, Err(ServiceError::UnexpectedResponse)));
    }
    Ok(())
}
