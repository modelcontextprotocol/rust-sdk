//! Tests for a session that `keep_alive` closes while a request is still
//! running: the client dropped the request's stream, the session worker quit,
//! and the handler has not returned yet.
//!
//! The session is gone from that moment on, so requests to it must not wait
//! for the handler before they get `404 Not Found`.
#![cfg(not(feature = "local"))]

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig},
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
        session::{
            SessionManager, SessionState, SessionStore, SessionStoreError,
            local::LocalSessionManager,
        },
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const KEEP_ALIVE: Duration = Duration::from_millis(200);
/// How long to wait for the session to be closed after its worker quit.
/// Shorter than the 5 s that the serve loop waits for a running handler after
/// its input ends.
const WORKER_QUIT_TIMEOUT: Duration = Duration::from_secs(3);

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const LIST_TOOLS: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
const PING: &str = r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#;

/// A server whose `tools/list` takes `delay` to answer.
#[derive(Clone)]
struct SlowListTools {
    delay: Duration,
    /// Notified when `tools/list` starts.
    started: Arc<Notify>,
    /// Set when `tools/list` returns or is cancelled.
    ended: Arc<AtomicBool>,
}

impl SlowListTools {
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            started: Arc::default(),
            ended: Arc::default(),
        }
    }
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl ServerHandler for SlowListTools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let _ended = SetOnDrop(self.ended.clone());
        self.started.notify_one();
        tokio::time::sleep(self.delay).await;
        Ok(ListToolsResult::default())
    }
}

#[derive(Default)]
struct InMemorySessionStore(tokio::sync::RwLock<HashMap<String, SessionState>>);

#[async_trait::async_trait]
impl SessionStore for InMemorySessionStore {
    async fn load(&self, session_id: &str) -> Result<Option<SessionState>, SessionStoreError> {
        Ok(self.0.read().await.get(session_id).cloned())
    }

    async fn store(&self, session_id: &str, state: &SessionState) -> Result<(), SessionStoreError> {
        self.0
            .write()
            .await
            .insert(session_id.to_owned(), state.clone());
        Ok(())
    }

    async fn delete(&self, session_id: &str) -> Result<(), SessionStoreError> {
        self.0.write().await.remove(session_id);
        Ok(())
    }
}

struct TestServer {
    address: SocketAddr,
    http: reqwest::Client,
    sessions: Arc<LocalSessionManager>,
    handler: SlowListTools,
    _shutdown: tokio_util::sync::DropGuard,
}

impl TestServer {
    async fn start(handler: SlowListTools, session_store: Option<Arc<dyn SessionStore>>) -> Self {
        let ct = CancellationToken::new();
        let mut sessions = LocalSessionManager::default();
        sessions.session_config.keep_alive = Some(KEEP_ALIVE);
        let sessions = Arc::new(sessions);

        let mut config = StreamableHttpServerConfig::default()
            .with_sse_keep_alive(None)
            .with_cancellation_token(ct.child_token());
        config.session_store = session_store;
        let service = StreamableHttpService::new(
            {
                let handler = handler.clone();
                move || Ok(handler.clone())
            },
            sessions.clone(),
            config,
        );

        let router = axum::Router::new().route_service("/mcp", service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn({
            let ct = ct.clone();
            async move {
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move { ct.cancelled_owned().await })
                    .await;
            }
        });

        Self {
            address,
            http: reqwest::Client::new(),
            sessions,
            handler,
            _shutdown: ct.drop_guard(),
        }
    }

    fn request(
        &self,
        method: reqwest::Method,
        session_id: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let request = self
            .http
            .request(method, format!("http://{}/mcp", self.address))
            .header("Accept", "application/json, text/event-stream")
            .header("Mcp-Protocol-Version", "2025-06-18");
        match session_id {
            Some(session_id) => request.header("Mcp-Session-Id", session_id),
            None => request,
        }
    }

    async fn post(&self, session_id: Option<&str>, body: &'static str) -> reqwest::Response {
        self.request(reqwest::Method::POST, session_id)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    /// Open a session, start a `tools/list` in it, drop that request's stream
    /// while the handler runs, and wait for the session to be closed.
    async fn abandon_request_in_new_session(&self) -> String {
        let response = self.post(None, INITIALIZE).await;
        assert_eq!(response.status(), 200);
        let session_id = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let response = self.post(Some(&session_id), INITIALIZED).await;
        assert_eq!(response.status(), 202);

        let call = self.post(Some(&session_id), LIST_TOOLS).await;
        assert_eq!(call.status(), 200);
        tokio::time::timeout(WORKER_QUIT_TIMEOUT, self.handler.started.notified())
            .await
            .expect("tools/list should start");
        drop(call);

        // The worker quits at the first idle deadline after the stream drops.
        // Requests would reset that deadline, so watch the session manager.
        let session: Arc<str> = Arc::from(session_id.as_str());
        tokio::time::timeout(WORKER_QUIT_TIMEOUT, async {
            while self.sessions.has_session(&session).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the session should be closed once its worker has quit");
        session_id
    }
}

#[tokio::test]
async fn request_gets_404_while_handler_of_closed_session_still_runs() {
    let server = TestServer::start(SlowListTools::new(Duration::from_secs(60)), None).await;
    let session_id = server.abandon_request_in_new_session().await;

    let response = server.post(Some(&session_id), PING).await;
    let status = response.status();
    let body = response.text().await.unwrap();

    assert_eq!(status, 404, "unexpected response body: {body}");
    assert!(
        !server.handler.ended.load(Ordering::SeqCst),
        "the handler should still be running when the session answers 404"
    );
}

#[tokio::test]
async fn session_restored_while_old_handler_runs_outlives_that_handler() {
    let store = Arc::new(InMemorySessionStore::default());
    let server = TestServer::start(
        SlowListTools::new(Duration::from_secs(2)),
        Some(store.clone()),
    )
    .await;
    let session_id = server.abandon_request_in_new_session().await;
    let session: Arc<str> = Arc::from(session_id.as_str());

    // A standalone stream restores the session from the store and keeps it
    // alive past `keep_alive` for as long as the response is held.
    let stream = server
        .request(reqwest::Method::GET, Some(&session_id))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    assert!(server.sessions.has_session(&session).await.unwrap());

    // The first session's serve loop finishes once its handler has ended. That
    // must not close the restored session, which has the same ID.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !server.handler.ended.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("tools/list should end");
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(
        server.sessions.has_session(&session).await.unwrap(),
        "the restored session should survive the end of the first session's serve loop"
    );
    drop(stream);
}
