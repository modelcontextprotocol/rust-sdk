#![cfg(not(feature = "local"))]
//! Notifications from one peer must reach the handler in the order they were
//! sent, also on a multi-thread runtime: progress must not go backwards and log
//! lines must not be shuffled.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use rmcp::{
    ClientHandler, Peer, RoleClient, RoleServer, ServerHandler, ServiceExt,
    handler::server::tool::ToolRouter,
    model::{
        CallToolRequestParams, ClientRequest, LoggingLevel, LoggingMessageNotificationParam,
        ProgressNotificationParam, Request, RequestMetaObject,
    },
    service::{NotificationContext, PeerRequestOptions},
    tool, tool_handler, tool_router,
};

const BURST: u32 = 200;
const ROUNDS: usize = 20;
const WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
struct RecordingClient {
    progress: Arc<Mutex<Vec<f64>>>,
    logs: Arc<Mutex<Vec<u64>>>,
}

impl ClientHandler for RecordingClient {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress.lock().unwrap().push(params.progress);
    }

    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        if let Some(seq) = params.data.as_u64() {
            self.logs.lock().unwrap().push(seq);
        }
    }
}

struct BurstServer {
    #[expect(dead_code, reason = "tool_handler macro accesses this router field")]
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl BurstServer {
    fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }

    /// Sends `BURST` progress and log notifications back to back.
    #[tool]
    async fn burst(
        meta: RequestMetaObject,
        client: Peer<RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        let token = meta
            .get_progress_token()
            .ok_or(rmcp::ErrorData::invalid_params("progress token required", None))?;
        for step in 0..BURST {
            let _ = client
                .notify_progress(ProgressNotificationParam::new(token.clone(), step as f64))
                .await;
            let _ = client
                .notify_logging_message(LoggingMessageNotificationParam::new(
                    LoggingLevel::Info,
                    serde_json::json!(step),
                ))
                .await;
        }
        Ok(())
    }
}

#[tool_handler]
impl ServerHandler for BurstServer {}

fn inversions<T: PartialOrd>(values: &[T]) -> usize {
    values.windows(2).filter(|w| w[1] < w[0]).count()
}

async fn wait_for_len<T>(values: &Mutex<Vec<T>>, len: u32) -> anyhow::Result<()> {
    tokio::time::timeout(WAIT, async {
        while values.lock().unwrap().len() < len as usize {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

async fn call_burst(peer: &Peer<RoleClient>) -> anyhow::Result<()> {
    peer
        .send_cancellable_request(
            ClientRequest::CallToolRequest(Request::new(CallToolRequestParams::new("burst"))),
            PeerRequestOptions::no_options(),
        )
        .await?
        .await_response()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_notifications_reach_handler_in_order() -> anyhow::Result<()> {
    let mut report = Vec::new();
    for _ in 0..ROUNDS {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            BurstServer::new().serve(server_io).await?.waiting().await?;
            anyhow::Ok(())
        });
        let client = RecordingClient::default();
        let service = client.clone().serve(client_io).await?;
        call_burst(service.peer()).await?;
        wait_for_len(&client.progress, BURST).await?;
        wait_for_len(&client.logs, BURST).await?;
        let progress = client.progress.lock().unwrap().clone();
        let logs = client.logs.lock().unwrap().clone();
        report.push((inversions(&progress), inversions(&logs)));
        service.cancel().await?;
        let _ = server.await;
    }
    println!("out-of-order (progress, log) per round of {BURST}: {report:?}");
    assert!(
        report.iter().all(|&(progress, logs)| progress == 0 && logs == 0),
        "notifications reached the handler out of order: {report:?}"
    );
    Ok(())
}

/// Holds every progress notification until the gate is opened.
#[derive(Clone)]
struct GatedClient {
    gate: Arc<tokio::sync::Semaphore>,
    recorder: RecordingClient,
}

impl ClientHandler for GatedClient {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        context: NotificationContext<RoleClient>,
    ) {
        let _permit = self.gate.acquire().await;
        self.recorder.on_progress(params, context).await;
    }

    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        context: NotificationContext<RoleClient>,
    ) {
        self.recorder.on_logging_message(params, context).await;
    }
}

// A progress consumer that is not keeping up must only hold back its own
// token, not the other notifications.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_stalled_progress_handler_does_not_hold_back_other_notifications()
-> anyhow::Result<()> {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        BurstServer::new().serve(server_io).await?.waiting().await?;
        anyhow::Ok(())
    });
    let client = GatedClient {
        gate: Arc::new(tokio::sync::Semaphore::new(0)),
        recorder: RecordingClient::default(),
    };
    let service = client.clone().serve(client_io).await?;
    call_burst(service.peer()).await?;

    wait_for_len(&client.recorder.logs, BURST).await?;
    assert!(client.recorder.progress.lock().unwrap().is_empty());
    assert_eq!(inversions(&client.recorder.logs.lock().unwrap()), 0);

    client.gate.add_permits(BURST as usize);
    wait_for_len(&client.recorder.progress, BURST).await?;
    assert_eq!(inversions(&client.recorder.progress.lock().unwrap()), 0);

    service.cancel().await?;
    let _ = server.await;
    Ok(())
}
