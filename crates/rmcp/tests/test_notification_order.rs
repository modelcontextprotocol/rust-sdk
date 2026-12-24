#![cfg(not(feature = "local"))]
//! Progress notifications of one token must reach the handler in the order
//! they were sent, also on a multi-thread runtime, so progress does not go
//! backwards. Other notifications are still handled concurrently.
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use rmcp::{
    ClientHandler, Peer, RoleClient, RoleServer, ServerHandler, ServiceExt,
    handler::server::tool::ToolRouter,
    model::{
        CallToolRequestParams, ClientRequest, ProgressNotificationParam, ProgressToken, Request,
        RequestMetaObject, ResourceUpdatedNotificationParam,
    },
    service::{NotificationContext, PeerRequestOptions},
    tool, tool_handler, tool_router,
};

const BURST: u32 = 200;
const ROUNDS: usize = 20;
const WAIT: Duration = Duration::from_secs(10);
const URI_PREFIX: &str = "test://burst/";

#[derive(Clone, Default)]
struct RecordingClient {
    progress: Arc<Mutex<HashMap<ProgressToken, Vec<f64>>>>,
    updates: Arc<Mutex<Vec<u32>>>,
}

impl RecordingClient {
    fn progress_of(&self, token: &ProgressToken) -> Vec<f64> {
        self.progress
            .lock()
            .unwrap()
            .get(token)
            .cloned()
            .unwrap_or_default()
    }

    fn updates(&self) -> Vec<u32> {
        self.updates.lock().unwrap().clone()
    }
}

impl ClientHandler for RecordingClient {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress
            .lock()
            .unwrap()
            .entry(params.progress_token)
            .or_default()
            .push(params.progress);
    }

    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        if let Some(step) = params.uri.strip_prefix(URI_PREFIX) {
            self.updates.lock().unwrap().push(step.parse().unwrap());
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

    /// Sends `BURST` progress and resource updated notifications back to back.
    #[tool]
    async fn burst(
        meta: RequestMetaObject,
        client: Peer<RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        let token = meta
            .get_progress_token()
            .ok_or(rmcp::ErrorData::invalid_params(
                "progress token required",
                None,
            ))?;
        for step in 0..BURST {
            let _ = client
                .notify_progress(ProgressNotificationParam::new(token.clone(), step as f64))
                .await;
            let uri = format!("{URI_PREFIX}{step}");
            let _ = client
                .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri))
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

fn steps(count: u32) -> Vec<f64> {
    (0..count).map(f64::from).collect()
}

async fn wait_until(mut done: impl FnMut() -> bool) -> anyhow::Result<()> {
    tokio::time::timeout(WAIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

/// Calls `burst` and returns the progress token it reported on.
async fn call_burst(peer: &Peer<RoleClient>) -> anyhow::Result<ProgressToken> {
    let handle = peer
        .send_cancellable_request(
            ClientRequest::CallToolRequest(Request::new(CallToolRequestParams::new("burst"))),
            PeerRequestOptions::no_options(),
        )
        .await?;
    let token = handle.progress_token.clone();
    tokio::time::timeout(WAIT, handle.await_response()).await??;
    Ok(token)
}

// The resource updates interleaved with the progress may arrive in any order;
// they only have to arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_progress_reaches_handler_in_order() -> anyhow::Result<()> {
    let mut report = Vec::new();
    let mut rounds = Vec::new();
    for _ in 0..ROUNDS {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            BurstServer::new().serve(server_io).await?.waiting().await?;
            anyhow::Ok(())
        });
        let client = RecordingClient::default();
        let service = client.clone().serve(client_io).await?;
        let token = call_burst(service.peer()).await?;
        wait_until(|| {
            client.progress_of(&token).len() >= BURST as usize
                && client.updates().len() >= BURST as usize
        })
        .await?;
        let progress = client.progress_of(&token);
        let mut updates = client.updates();
        updates.sort_unstable();
        report.push(inversions(&progress));
        rounds.push((progress, updates));
        service.cancel().await?;
        let _ = server.await;
    }
    println!("times progress went backwards, per round of {BURST}: {report:?}");
    for (round, (progress, updates)) in rounds.into_iter().enumerate() {
        assert_eq!(
            progress,
            steps(BURST),
            "progress in round {round}, times it went backwards per round: {report:?}"
        );
        assert_eq!(
            updates,
            (0..BURST).collect::<Vec<_>>(),
            "resource updates in round {round}"
        );
    }
    Ok(())
}

/// Holds every progress notification of the first token it sees until the
/// gate is opened.
#[derive(Clone)]
struct GatedClient {
    gated_token: Arc<Mutex<Option<ProgressToken>>>,
    gate: Arc<tokio::sync::Semaphore>,
    recorder: RecordingClient,
}

impl ClientHandler for GatedClient {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        context: NotificationContext<RoleClient>,
    ) {
        let gated = self
            .gated_token
            .lock()
            .unwrap()
            .get_or_insert_with(|| params.progress_token.clone())
            == &params.progress_token;
        let _permit = if gated {
            Some(self.gate.acquire().await)
        } else {
            None
        };
        self.recorder.on_progress(params, context).await;
    }

    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        context: NotificationContext<RoleClient>,
    ) {
        self.recorder.on_resource_updated(params, context).await;
    }
}

// A progress consumer that is not keeping up must only hold back its own
// token, not the progress of another request or other notifications.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_stalled_progress_handler_only_holds_back_its_token() -> anyhow::Result<()> {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        BurstServer::new().serve(server_io).await?.waiting().await?;
        anyhow::Ok(())
    });
    let client = GatedClient {
        gated_token: Arc::default(),
        gate: Arc::new(tokio::sync::Semaphore::new(0)),
        recorder: RecordingClient::default(),
    };
    let service = client.clone().serve(client_io).await?;
    let (first, second) = tokio::try_join!(call_burst(service.peer()), call_burst(service.peer()))?;

    // The responses can arrive before any progress handler has run.
    wait_until(|| client.gated_token.lock().unwrap().is_some()).await?;
    let gated = client
        .gated_token
        .lock()
        .unwrap()
        .clone()
        .expect("checked above");
    let free = if gated == first { second } else { first };
    let recorder = &client.recorder;
    wait_until(|| {
        recorder.progress_of(&free).len() >= BURST as usize
            && recorder.updates().len() >= 2 * BURST as usize
    })
    .await?;
    assert_eq!(recorder.progress_of(&free), steps(BURST));
    assert!(recorder.progress_of(&gated).is_empty());

    client.gate.add_permits(BURST as usize);
    wait_until(|| recorder.progress_of(&gated).len() >= BURST as usize).await?;
    assert_eq!(recorder.progress_of(&gated), steps(BURST));

    service.cancel().await?;
    let _ = server.await;
    Ok(())
}

/// Holds every resource updated notification until the gate is opened and
/// counts the calls that have started.
#[derive(Clone)]
struct GatedUpdatesClient {
    gate: Arc<tokio::sync::Semaphore>,
    started: Arc<AtomicUsize>,
    recorder: RecordingClient,
    tool_list_changed: Arc<tokio::sync::Notify>,
}

impl ClientHandler for GatedUpdatesClient {
    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        context: NotificationContext<RoleClient>,
    ) {
        self.started.fetch_add(1, Ordering::SeqCst);
        let _permit = self.gate.acquire().await;
        self.recorder.on_resource_updated(params, context).await;
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.tool_list_changed.notify_one();
    }
}

// Only progress is ordered: the handlers of other notifications still run
// concurrently, so one that has not returned holds back neither the next
// notification of its method nor those of other methods.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_other_notifications_are_handled_concurrently() -> anyhow::Result<()> {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let client = GatedUpdatesClient {
        gate: Arc::new(tokio::sync::Semaphore::new(0)),
        started: Arc::default(),
        recorder: RecordingClient::default(),
        tool_list_changed: Arc::default(),
    };
    let server = BurstServer::new().serve(server_io);
    let service = client.clone().serve(client_io);
    let (server, service) = tokio::join!(server, service);
    let (server, service) = (server?, service?);

    for step in 0..BURST {
        let uri = format!("{URI_PREFIX}{step}");
        server
            .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri))
            .await?;
    }
    server.notify_tool_list_changed().await?;
    tokio::time::timeout(WAIT, client.tool_list_changed.notified()).await?;
    wait_until(|| client.started.load(Ordering::SeqCst) >= BURST as usize).await?;
    assert!(client.recorder.updates().is_empty());

    client.gate.add_permits(BURST as usize);
    let recorder = &client.recorder;
    wait_until(|| recorder.updates().len() >= BURST as usize).await?;
    let mut updates = recorder.updates();
    updates.sort_unstable();
    assert_eq!(updates, (0..BURST).collect::<Vec<_>>());

    service.cancel().await?;
    server.cancel().await?;
    Ok(())
}
