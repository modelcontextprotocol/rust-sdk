#![cfg(all(
    feature = "client",
    feature = "server",
    feature = "transport-streamable-http-client-reqwest",
    feature = "transport-streamable-http-server",
    not(feature = "local")
))]

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures::Stream;
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        ClientConfig, ClientJsonRpcMessage, DiscoverRequestMethod, DiscoverResult, ErrorCode,
        InitializeRequestParams, InitializeResult, ProtocolVersion, ServerJsonRpcMessage,
    },
    service::{ClientInitializeError, RequestContext},
    transport::{
        StreamableHttpClientTransport, Transport,
        streamable_http_client::StreamableHttpClientTransportConfig,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService,
            session::{
                RestoreOutcome, ServerSseMessage, SessionId, SessionManager, SessionState,
                SessionStore, SessionStoreError, local::LocalSessionManager,
            },
        },
    },
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

mod common;
use common::calculator::Calculator;

// ---------------------------------------------------------------------------
// Shared in-memory store used across tests
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct InMemorySessionStore(Arc<RwLock<HashMap<String, SessionState>>>);

impl InMemorySessionStore {
    fn new() -> Self {
        Self::default()
    }

    async fn len(&self) -> usize {
        self.0.read().await.len()
    }
}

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

// ---------------------------------------------------------------------------
// Helper: spin up a StreamableHttpService backed by the given store and
// return the bound address together with the cancellation token.
// ---------------------------------------------------------------------------

fn make_service(
    session_store: Arc<dyn SessionStore>,
    ct: &CancellationToken,
) -> StreamableHttpService<Calculator, LocalSessionManager> {
    StreamableHttpService::new(|| Ok(Calculator::new()), Default::default(), {
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = true;
        cfg.sse_keep_alive = None;
        cfg.cancellation_token = ct.child_token();
        cfg.session_store = Some(session_store);
        cfg
    })
}

// ---------------------------------------------------------------------------
// Test 1 — state is persisted to the store after a successful handshake
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_session_state_persisted_to_store() -> anyhow::Result<()> {
    let store = Arc::new(InMemorySessionStore::new());
    let ct = CancellationToken::new();
    let service = make_service(store.clone(), &ct);

    let router = axum::Router::new().route_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let handle = tokio::spawn({
        let ct = ct.clone();
        async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { ct.cancelled_owned().await })
                .await;
        }
    });

    // Connect a full client — this performs the initialize + initialized handshake.
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp")),
    );
    let client = ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(transport)
        .await?;

    // Make a real request so the session is fully active.
    let _tools = client.list_all_tools().await?;

    // The store should now contain exactly one session entry.
    assert_eq!(
        store.len().await,
        1,
        "session state should be persisted to the store after initialization"
    );

    // Verify the stored state contains the expected client info.
    let entries = store.0.read().await;
    let state = entries.values().next().expect("store entry should exist");
    assert_eq!(
        state.initialize_params.client_info.name, "rmcp",
        "stored client_info.name should match the rmcp client"
    );

    let _ = client.cancel().await;
    ct.cancel();
    handle.await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Test 2 — store entry is removed when the client sends HTTP DELETE
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_session_state_deleted_from_store_on_delete() -> anyhow::Result<()> {
    let store = Arc::new(InMemorySessionStore::new());
    let session_manager = Arc::new(LocalSessionManager::default());
    let ct = CancellationToken::new();

    let service = StreamableHttpService::new(|| Ok(Calculator::new()), session_manager.clone(), {
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = true;
        cfg.sse_keep_alive = None;
        cfg.cancellation_token = ct.child_token();
        cfg.session_store = Some(store.clone());
        cfg
    });

    let router = axum::Router::new().route_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let handle = tokio::spawn({
        let ct = ct.clone();
        async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { ct.cancelled_owned().await })
                .await;
        }
    });

    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp")),
    );
    let client = ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(transport)
        .await?;
    let _tools = client.list_all_tools().await?;

    assert_eq!(store.len().await, 1, "store should have one entry");

    // Get the session ID from the server's in-memory map.
    let session_id = {
        let sessions = session_manager.sessions.read().await;
        sessions
            .keys()
            .next()
            .cloned()
            .expect("session should exist")
    };

    // Send an explicit HTTP DELETE — this is the signal to remove from store.
    let http_client = reqwest::Client::new();
    let response = http_client
        .delete(format!("http://{addr}/mcp"))
        .header("mcp-session-id", session_id.as_ref())
        .send()
        .await?;
    assert_eq!(response.status(), 202);

    assert_eq!(
        store.len().await,
        0,
        "store entry should be removed after explicit DELETE"
    );

    let _ = client.cancel().await;
    ct.cancel();
    handle.await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Helper: spin up a server on an ephemeral port and return its address and
// the join handle.  The server shuts down when `ct` is cancelled.
// ---------------------------------------------------------------------------

fn spawn_server(
    session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Arc<LocalSessionManager>,
    ct: &CancellationToken,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let svc = StreamableHttpService::new(|| Ok(Calculator::new()), session_manager, {
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = true;
        cfg.sse_keep_alive = None;
        cfg.cancellation_token = ct.child_token();
        cfg.session_store = session_store;
        cfg
    });
    // Use std::net::TcpListener so the port is bound synchronously before
    // we return — avoids a race between returning the addr and the server
    // actually starting to accept connections.
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
    let router = axum::Router::new().route_service("/mcp", svc);
    let handle = tokio::spawn({
        let ct = ct.clone();
        async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { ct.cancelled_owned().await })
                .await;
        }
    });
    (addr, handle)
}

// ---------------------------------------------------------------------------
// Test 3 — cross-instance session restore
//
// Both halves follow the same structure:
//
//   Instance A   initializes the session (session state may be saved to store)
//   Instance A   is fully shut down
//   Instance B   (fresh, no in-memory state) receives a request for the old ID
//
// Without a store → 404.  With a shared store → transparent restore.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_cross_instance_session_restore() -> anyhow::Result<()> {
    let http = reqwest::Client::new();

    // -----------------------------------------------------------------------
    // Negative check: no session store → instance B returns 404.
    // -----------------------------------------------------------------------
    {
        // --- Instance A (no store): initialize ---
        let ct_a = CancellationToken::new();
        let (addr_a, srv_a) = spawn_server(None, Arc::new(LocalSessionManager::default()), &ct_a);

        let init_resp = http
            .post(format!("http://{addr_a}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#)
            .send()
            .await?;
        assert_eq!(
            init_resp.status(),
            200,
            "instance A: initialize should succeed"
        );
        let session_id = init_resp
            .headers()
            .get("mcp-session-id")
            .expect("session ID header must be present")
            .to_str()?
            .to_owned();

        // Shut down instance A completely.
        ct_a.cancel();
        srv_a.await?;

        // --- Instance B (no store, fresh state): send request ---
        let ct_b = CancellationToken::new();
        let (addr_b, srv_b) = spawn_server(None, Arc::new(LocalSessionManager::default()), &ct_b);

        let resp = http
            .post(format!("http://{addr_b}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-session-id", &session_id)
            .body(r#"{"jsonrpc":"2.0","id":2,"method":"ping","params":{}}"#)
            .send()
            .await?;
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::NOT_FOUND,
            "without a session store, instance B must return 404 for an unknown session ID"
        );

        ct_b.cancel();
        srv_b.await?;
    }

    // -----------------------------------------------------------------------
    // Positive check: shared session store → instance B restores transparently.
    // -----------------------------------------------------------------------
    {
        let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());

        // --- Instance A (with store): initialize ---
        let ct_a = CancellationToken::new();
        let sm_a = Arc::new(LocalSessionManager::default());
        let (addr_a, srv_a) = spawn_server(Some(store.clone()), sm_a.clone(), &ct_a);

        let init_resp = http
            .post(format!("http://{addr_a}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#)
            .send()
            .await?;
        assert_eq!(
            init_resp.status(),
            200,
            "instance A: initialize should succeed"
        );
        let original_session_id = init_resp
            .headers()
            .get("mcp-session-id")
            .expect("session ID header must be present")
            .to_str()?
            .to_owned();

        // Confirm the session was persisted.
        let store_ref = store
            .load(&original_session_id)
            .await
            .expect("store load should not error");
        assert!(
            store_ref.is_some(),
            "store should hold the session after initialization"
        );

        // Shut down instance A completely — session lives only in the store now.
        ct_a.cancel();
        srv_a.await?;

        // --- Instance B (same store, fresh in-memory state): send request ---
        let ct_b = CancellationToken::new();
        let sm_b = Arc::new(LocalSessionManager::default());
        let (addr_b, srv_b) = spawn_server(Some(store.clone()), sm_b.clone(), &ct_b);

        let resp = http
            .post(format!("http://{addr_b}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-session-id", &original_session_id)
            .body(r#"{"jsonrpc":"2.0","id":2,"method":"ping","params":{}}"#)
            .send()
            .await?;
        assert_eq!(
            resp.status(),
            200,
            "instance B: request must succeed after transparent restore"
        );

        // The session must be in instance B's memory under the ORIGINAL ID.
        {
            let sessions = sm_b.sessions.read().await;
            let restored_id = sessions
                .keys()
                .next()
                .expect("session should exist in instance B after restore");
            assert_eq!(
                restored_id.as_ref(),
                original_session_id.as_str(),
                "restored session must keep the original session ID"
            );
        }

        ct_b.cancel();
        srv_b.await?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Test 4 — companion to Test 1: at LATEST the lifecycle lives in `_meta`, so
// the server answers statelessly and creates no session.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_no_session_created_at_latest_protocol_version() -> anyhow::Result<()> {
    let store = Arc::new(InMemorySessionStore::new());
    let session_manager = Arc::new(LocalSessionManager::default());
    let ct = CancellationToken::new();
    let (addr, handle) = spawn_server(Some(store.clone()), session_manager.clone(), &ct);

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", ProtocolVersion::LATEST.as_str())
        // Required by SEP-2243 from 2026-07-28 onward.
        .header("mcp-method", "tools/list")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": ProtocolVersion::LATEST.as_str(),
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }))
        .send()
        .await?;

    assert!(response.status().is_success(), "got {}", response.status());
    assert!(
        response.headers().get("mcp-session-id").is_none(),
        "no session id should be assigned"
    );
    // Drain the body so the request is fully handled before asserting on state.
    let _ = response.bytes().await?;

    assert_eq!(store.len().await, 0, "no session should be persisted");
    assert_eq!(
        session_manager.sessions.read().await.len(),
        0,
        "no in-memory session should be created"
    );

    ct.cancel();
    handle.await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Test 5 — DELETE for a session the server does not have
//
// Once a session is terminated, the server must answer requests that carry its
// ID with 404. DELETE is such a request: 202 would tell the client that a
// session was closed when there was none.
// ---------------------------------------------------------------------------

const INITIALIZE_BODY: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;

async fn initialize(http: &reqwest::Client, addr: std::net::SocketAddr) -> anyhow::Result<String> {
    let response = http
        .post(format!("http://{addr}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(INITIALIZE_BODY)
        .send()
        .await?;
    assert_eq!(response.status(), 200, "initialize should succeed");
    Ok(response
        .headers()
        .get("mcp-session-id")
        .expect("session ID header must be present")
        .to_str()?
        .to_owned())
}

async fn delete(
    http: &reqwest::Client,
    addr: std::net::SocketAddr,
    session_id: &str,
) -> anyhow::Result<reqwest::StatusCode> {
    Ok(http
        .delete(format!("http://{addr}/mcp"))
        .header("mcp-session-id", session_id)
        .send()
        .await?
        .status())
}

#[tokio::test]
async fn test_delete_of_unknown_session_returns_404() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let ct = CancellationToken::new();
    let (addr, server) = spawn_server(None, Arc::new(LocalSessionManager::default()), &ct);

    assert_eq!(
        delete(&http, addr, "never-issued").await?,
        reqwest::StatusCode::NOT_FOUND,
        "a session ID the server never issued"
    );

    let session_id = initialize(&http, addr).await?;
    assert_eq!(
        delete(&http, addr, &session_id).await?,
        reqwest::StatusCode::ACCEPTED,
        "a live session"
    );
    assert_eq!(
        delete(&http, addr, &session_id).await?,
        reqwest::StatusCode::NOT_FOUND,
        "a session that was already terminated"
    );

    ct.cancel();
    server.await?;
    Ok(())
}

#[tokio::test]
async fn test_delete_reaches_session_held_only_by_the_store() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let store = Arc::new(InMemorySessionStore::new());

    // Instance A initializes the session, then goes away.
    let ct_a = CancellationToken::new();
    let (addr_a, server_a) = spawn_server(
        Some(store.clone()),
        Arc::new(LocalSessionManager::default()),
        &ct_a,
    );
    let session_id = initialize(&http, addr_a).await?;
    ct_a.cancel();
    server_a.await?;
    assert_eq!(store.len().await, 1, "the session outlives instance A");

    // Instance B has no in-memory state for it, only the shared store.
    let ct_b = CancellationToken::new();
    let (addr_b, server_b) = spawn_server(
        Some(store.clone()),
        Arc::new(LocalSessionManager::default()),
        &ct_b,
    );
    assert_eq!(
        delete(&http, addr_b, &session_id).await?,
        reqwest::StatusCode::ACCEPTED,
        "a session known to the store is terminated"
    );
    assert_eq!(store.len().await, 0, "the store entry is removed");
    assert_eq!(
        delete(&http, addr_b, &session_id).await?,
        reqwest::StatusCode::NOT_FOUND,
        "the session is now unknown to the store too"
    );

    ct_b.cancel();
    server_b.await?;
    Ok(())
}

/// A store whose backend is down: every `load` fails.
struct FailingLoadSessionStore;

#[async_trait::async_trait]
impl SessionStore for FailingLoadSessionStore {
    async fn load(&self, _session_id: &str) -> Result<Option<SessionState>, SessionStoreError> {
        Err("store backend unavailable".into())
    }

    async fn store(
        &self,
        _session_id: &str,
        _state: &SessionState,
    ) -> Result<(), SessionStoreError> {
        Ok(())
    }

    async fn delete(&self, _session_id: &str) -> Result<(), SessionStoreError> {
        Ok(())
    }
}

#[tokio::test]
async fn test_delete_answers_500_when_the_store_load_fails() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let ct = CancellationToken::new();
    let (addr, server) = spawn_server(
        Some(Arc::new(FailingLoadSessionStore)),
        Arc::new(LocalSessionManager::default()),
        &ct,
    );

    // The local manager has no such session, so the handler asks the store,
    // which cannot answer. That is a server error, not a 404.
    let response = http
        .delete(format!("http://{addr}/mcp"))
        .header("mcp-session-id", "held-by-another-instance")
        .send()
        .await?;
    assert_eq!(
        response.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    let body = response.text().await?;
    assert!(
        body.contains("load session") && body.contains("store backend unavailable"),
        "unexpected body: {body}"
    );

    ct.cancel();
    server.await?;
    Ok(())
}

/// Wrapper around [`LocalSessionManager`] that pauses `initialize_session`
/// after `restore_session` inserts the handle into `sessions`, exposing the
/// window before the replayed `initialize` handshake completes.
struct PauseInitSessionManager {
    inner: Arc<LocalSessionManager>,
    init_entered: tokio::sync::Notify,
    release_init: tokio::sync::Notify,
    second_has_session: tokio::sync::Notify,
    has_session_calls: std::sync::atomic::AtomicUsize,
}

impl rmcp::transport::streamable_http_server::session::SessionManager for PauseInitSessionManager {
    type Error = <LocalSessionManager as rmcp::transport::streamable_http_server::session::SessionManager>::Error;
    type Transport = <LocalSessionManager as rmcp::transport::streamable_http_server::session::SessionManager>::Transport;

    fn create_session(
        &self,
    ) -> impl std::future::Future<
        Output = Result<
            (
                rmcp::transport::streamable_http_server::SessionId,
                Self::Transport,
            ),
            Self::Error,
        >,
    > + Send {
        self.inner.create_session()
    }

    fn initialize_session(
        &self,
        id: &rmcp::transport::streamable_http_server::SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> impl std::future::Future<Output = Result<rmcp::model::ServerJsonRpcMessage, Self::Error>> + Send
    {
        let inner = self.inner.clone();
        let id = id.clone();
        async move {
            self.init_entered.notify_one();
            self.release_init.notified().await;
            inner.initialize_session(&id, message).await
        }
    }

    fn has_session(
        &self,
        id: &rmcp::transport::streamable_http_server::SessionId,
    ) -> impl std::future::Future<Output = Result<bool, Self::Error>> + Send {
        let inner = self.inner.clone();
        let id = id.clone();
        let call = self
            .has_session_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async move {
            let exists = inner.has_session(&id).await?;
            if call >= 1 && exists {
                self.second_has_session.notify_one();
            }
            Ok(exists)
        }
    }

    fn close_session(
        &self,
        id: &rmcp::transport::streamable_http_server::SessionId,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close_session(id)
    }

    fn create_stream(
        &self,
        id: &rmcp::transport::streamable_http_server::SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> impl std::future::Future<
        Output = Result<
            impl futures::Stream<
                Item = rmcp::transport::streamable_http_server::session::ServerSseMessage,
            > + Send
            + Sync
            + 'static,
            Self::Error,
        >,
    > + Send {
        self.inner.create_stream(id, message)
    }

    fn create_standalone_stream(
        &self,
        id: &rmcp::transport::streamable_http_server::SessionId,
    ) -> impl std::future::Future<
        Output = Result<
            impl futures::Stream<
                Item = rmcp::transport::streamable_http_server::session::ServerSseMessage,
            > + Send
            + Sync
            + 'static,
            Self::Error,
        >,
    > + Send {
        self.inner.create_standalone_stream(id)
    }

    fn resume(
        &self,
        id: &rmcp::transport::streamable_http_server::SessionId,
        last_event_id: String,
    ) -> impl std::future::Future<
        Output = Result<
            impl futures::Stream<
                Item = rmcp::transport::streamable_http_server::session::ServerSseMessage,
            > + Send
            + Sync
            + 'static,
            Self::Error,
        >,
    > + Send {
        self.inner.resume(id, last_event_id)
    }

    fn accept_message(
        &self,
        id: &rmcp::transport::streamable_http_server::SessionId,
        message: rmcp::model::ClientJsonRpcMessage,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        self.inner.accept_message(id, message)
    }

    fn restore_session(
        &self,
        id: rmcp::transport::streamable_http_server::SessionId,
    ) -> impl std::future::Future<
        Output = Result<
            rmcp::transport::streamable_http_server::session::RestoreOutcome<Self::Transport>,
            Self::Error,
        >,
    > + Send {
        self.inner.restore_session(id)
    }

    fn is_session_gone(&self, error: &Self::Error) -> bool {
        self.inner.is_session_gone(error)
    }
}

#[tokio::test]
async fn test_concurrent_request_waits_for_in_flight_session_restore() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());

    let ct_a = CancellationToken::new();
    let (addr_a, srv_a) = spawn_server(
        Some(store.clone()),
        Arc::new(LocalSessionManager::default()),
        &ct_a,
    );
    let init_resp = http
        .post(format!("http://{addr_a}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#)
        .send()
        .await?;
    assert_eq!(init_resp.status(), 200);
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .expect("session ID header must be present")
        .to_str()?
        .to_owned();
    let _ = init_resp.bytes().await?;
    ct_a.cancel();
    srv_a.await?;

    let manager_b = Arc::new(PauseInitSessionManager {
        inner: Arc::new(LocalSessionManager::default()),
        init_entered: tokio::sync::Notify::new(),
        release_init: tokio::sync::Notify::new(),
        second_has_session: tokio::sync::Notify::new(),
        has_session_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let ct_b = CancellationToken::new();
    let svc_b = StreamableHttpService::new(|| Ok(Calculator::new()), manager_b.clone(), {
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = true;
        cfg.sse_keep_alive = None;
        cfg.cancellation_token = ct_b.child_token();
        cfg.session_store = Some(store);
        cfg
    });
    let router_b = axum::Router::new().route_service("/mcp", svc_b);
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr_b = listener_b.local_addr()?;
    let srv_b = tokio::spawn({
        let ct = ct_b.clone();
        async move {
            let _ = axum::serve(listener_b, router_b)
                .with_graceful_shutdown(async move { ct.cancelled_owned().await })
                .await;
        }
    });

    let req_a = {
        let http = http.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            http.post(format!("http://{addr_b}/mcp"))
                .header("accept", "application/json, text/event-stream")
                .header("content-type", "application/json")
                .header("mcp-session-id", &session_id)
                .header("mcp-protocol-version", "2025-06-18")
                .body(r#"{"jsonrpc":"2.0","id":2,"method":"ping","params":{}}"#)
                .send()
                .await
        })
    };

    manager_b.init_entered.notified().await;

    let req_b = {
        let http = http.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            http.post(format!("http://{addr_b}/mcp"))
                .header("accept", "application/json, text/event-stream")
                .header("content-type", "application/json")
                .header("mcp-session-id", &session_id)
                .header("mcp-protocol-version", "2025-06-18")
                .body(r#"{"jsonrpc":"2.0","id":3,"method":"ping","params":{}}"#)
                .send()
                .await
        })
    };

    manager_b.second_has_session.notified().await;
    // Yield so Request B advances past `has_session` into `create_stream` on
    // the buggy base, or blocks in `wait_for_restoring_session` with the fix.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !req_b.is_finished(),
        "request B must wait for the in-flight restore before returning"
    );
    manager_b.release_init.notify_one();

    let resp_a = tokio::time::timeout(std::time::Duration::from_secs(5), req_a).await???;
    let resp_b = tokio::time::timeout(std::time::Duration::from_secs(5), req_b).await???;
    let status_a = resp_a.status();
    let body_a = resp_a.text().await?;
    let status_b = resp_b.status();
    let body_b = resp_b.text().await?;

    assert_eq!(status_a, 200, "request A failed: {body_a}");
    assert_eq!(status_b, 200, "request B failed: {body_b}");

    ct_b.cancel();
    srv_b.await?;
    Ok(())
}

#[derive(Default)]
struct RecordingSessionManager {
    inner: LocalSessionManager,
    created_ids: Mutex<Vec<SessionId>>,
}

impl SessionManager for RecordingSessionManager {
    type Error = <LocalSessionManager as SessionManager>::Error;
    type Transport = <LocalSessionManager as SessionManager>::Transport;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        let (id, transport) = self.inner.create_session().await?;
        self.created_ids.lock().unwrap().push(id.clone());
        Ok((id, transport))
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        self.inner.initialize_session(id, message).await
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        self.inner.has_session(id).await
    }

    fn is_session_gone(&self, error: &Self::Error) -> bool {
        self.inner.is_session_gone(error)
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        self.inner.close_session(id).await
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.inner.create_stream(id, message).await
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        self.inner.accept_message(id, message).await
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.inner.create_standalone_stream(id).await
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.inner.resume(id, last_event_id).await
    }

    async fn restore_session(
        &self,
        id: SessionId,
    ) -> Result<RestoreOutcome<Self::Transport>, Self::Error> {
        self.inner.restore_session(id).await
    }
}

#[derive(Clone, Default)]
struct RejectingInitializeHandler;

impl ServerHandler for RejectingInitializeHandler {
    async fn initialize(
        &self,
        _request: InitializeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        Err(ErrorData::invalid_request("not allowed", None))
    }
}

#[derive(Clone, Default)]
struct LegacyRejectingInitializeHandler {
    discover_calls: Arc<AtomicUsize>,
    initialize_calls: Arc<AtomicUsize>,
}

impl ServerHandler for LegacyRejectingInitializeHandler {
    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        self.discover_calls.fetch_add(1, Ordering::SeqCst);
        Err(ErrorData::method_not_found::<DiscoverRequestMethod>())
    }

    async fn initialize(
        &self,
        _request: InitializeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        self.initialize_calls.fetch_add(1, Ordering::SeqCst);
        Err(ErrorData::invalid_request("not allowed", None))
    }
}

#[derive(Clone, Default)]
struct ModernOnlyHandler;

const MODERN_ONLY_VERSIONS: &[ProtocolVersion] = &[ProtocolVersion::V_2026_07_28];

impl ServerHandler for ModernOnlyHandler {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(MODERN_ONLY_VERSIONS)
    }
}

fn spawn_handler_server<S, M>(
    make_handler: impl Fn() -> S + Send + Sync + 'static,
    session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Arc<M>,
    ct: &CancellationToken,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>)
where
    S: ServerHandler + Send + 'static,
    M: SessionManager,
{
    let svc = StreamableHttpService::new(move || Ok(make_handler()), session_manager, {
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = true;
        cfg.sse_keep_alive = None;
        cfg.cancellation_token = ct.child_token();
        cfg.session_store = session_store;
        cfg
    });
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
    let router = axum::Router::new().route_service("/mcp", svc);
    let handle = tokio::spawn({
        let ct = ct.clone();
        async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { ct.cancelled_owned().await })
                .await;
        }
    });
    (addr, handle)
}

fn parse_sse_json_payload(body: &str) -> serde_json::Value {
    let data = body
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .find(|payload| !payload.is_empty())
        .unwrap_or_else(|| panic!("expected non-empty SSE data line, got: {body:?}"));
    serde_json::from_str(data)
        .unwrap_or_else(|err| panic!("expected JSON SSE payload, got {data:?}: {err}"))
}

#[tokio::test]
async fn test_rejected_initialize_does_not_persist_or_return_session_id() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let store = Arc::new(InMemorySessionStore::new());
    let session_manager = Arc::new(RecordingSessionManager::default());
    let ct = CancellationToken::new();
    let (addr, server) = spawn_handler_server(
        RejectingInitializeHandler::default,
        Some(store.clone()),
        session_manager.clone(),
        &ct,
    );

    for _ in 0..3 {
        let response = http
            .post(format!("http://{addr}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(INITIALIZE_BODY)
            .send()
            .await?;

        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(
            response.headers().get("mcp-session-id").is_none(),
            "rejected initialize must not return Mcp-Session-Id"
        );
        let payload = parse_sse_json_payload(&response.text().await?);
        assert_eq!(
            payload["error"]["code"].as_i64(),
            Some(i64::from(ErrorCode::INVALID_REQUEST.0)),
            "rejected initialize must keep the handler JSON-RPC error code: {payload}"
        );
        assert_eq!(payload["error"]["message"].as_str(), Some("not allowed"));
    }

    assert_eq!(
        store.len().await,
        0,
        "rejected initialize must not persist any session state"
    );
    assert!(
        session_manager.inner.sessions.read().await.is_empty(),
        "rejected initialize must not leave an in-memory session behind"
    );

    let last_session_id = session_manager
        .created_ids
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("initialize should have allocated an internal session ID");
    let ping = http
        .post(format!("http://{addr}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", "2025-11-25")
        .header("mcp-session-id", last_session_id.as_ref())
        .body(r#"{"jsonrpc":"2.0","id":2,"method":"ping","params":{}}"#)
        .send()
        .await?;

    assert_eq!(
        ping.status(),
        reqwest::StatusCode::NOT_FOUND,
        "follow-up request with rejected session ID must return 404, not 500"
    );

    ct.cancel();
    server.await?;
    Ok(())
}

#[tokio::test]
async fn test_version_mismatch_initialize_does_not_persist_or_return_session_id()
-> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let store = Arc::new(InMemorySessionStore::new());
    let session_manager = Arc::new(RecordingSessionManager::default());
    let ct = CancellationToken::new();
    let (addr, server) = spawn_handler_server(
        ModernOnlyHandler::default,
        Some(store.clone()),
        session_manager.clone(),
        &ct,
    );

    let response = http
        .post(format!("http://{addr}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(INITIALIZE_BODY)
        .send()
        .await?;

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(
        response.headers().get("mcp-session-id").is_none(),
        "version-rejected initialize must not return Mcp-Session-Id"
    );
    let payload = parse_sse_json_payload(&response.text().await?);
    assert_eq!(
        payload["error"]["code"].as_i64(),
        Some(i64::from(ErrorCode::UNSUPPORTED_PROTOCOL_VERSION.0)),
        "version-rejected initialize must keep UNSUPPORTED_PROTOCOL_VERSION: {payload}"
    );
    assert_eq!(
        store.len().await,
        0,
        "version-rejected initialize must not persist any session state"
    );
    assert!(
        session_manager.inner.sessions.read().await.is_empty(),
        "version-rejected initialize must not leave an in-memory session behind"
    );

    let session_id = session_manager
        .created_ids
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("initialize should have allocated an internal session ID");
    let ping = http
        .post(format!("http://{addr}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", "2025-11-25")
        .header("mcp-session-id", session_id.as_ref())
        .body(r#"{"jsonrpc":"2.0","id":2,"method":"ping","params":{}}"#)
        .send()
        .await?;

    assert_eq!(
        ping.status(),
        reqwest::StatusCode::NOT_FOUND,
        "follow-up request with version-rejected session ID must return 404"
    );

    ct.cancel();
    server.await?;
    Ok(())
}

#[tokio::test]
async fn test_client_requiring_session_preserves_initialize_jsonrpc_error() -> anyhow::Result<()> {
    let store = Arc::new(InMemorySessionStore::new());
    let session_manager = Arc::new(RecordingSessionManager::default());
    let ct = CancellationToken::new();
    let (addr, server) = spawn_handler_server(
        RejectingInitializeHandler::default,
        Some(store.clone()),
        session_manager.clone(),
        &ct,
    );

    // Legacy initialize startup with allow_stateless = false must surface JsonRpcError, not ConnectionClosed.
    let mut legacy_cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp"));
    legacy_cfg.allow_stateless = false;
    let legacy_transport = StreamableHttpClientTransport::from_config(legacy_cfg);
    match ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(legacy_transport)
        .await
    {
        Err(ClientInitializeError::JsonRpcError(error)) => {
            assert_eq!(error.code, ErrorCode::INVALID_REQUEST);
            assert_eq!(error.message, "not allowed");
        }
        other => panic!("expected ClientInitializeError::JsonRpcError, got: {other:?}"),
    }

    assert_eq!(
        store.len().await,
        0,
        "rejected client initialize must not persist any session"
    );
    assert!(
        session_manager.inner.sessions.read().await.is_empty(),
        "rejected client initialize must not leave an in-memory session behind"
    );

    ct.cancel();
    server.await?;

    // Fallback initialize (Auto probing server/discover against a legacy server that rejects it)
    // with allow_stateless = false must preserve the server's JSON-RPC error instead of failing
    // on missing session ID.
    let fallback_handler = LegacyRejectingInitializeHandler::default();
    let discover_calls = fallback_handler.discover_calls.clone();
    let initialize_calls = fallback_handler.initialize_calls.clone();
    let fallback_session_manager = Arc::new(RecordingSessionManager::default());
    let ct_fallback = CancellationToken::new();
    let (addr_fallback, server_fallback) = spawn_handler_server(
        move || fallback_handler.clone(),
        Some(store.clone()),
        fallback_session_manager.clone(),
        &ct_fallback,
    );
    let mut fallback_cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr_fallback}/mcp"));
    fallback_cfg.allow_stateless = false;
    let fallback_transport = StreamableHttpClientTransport::from_config(fallback_cfg);
    match ClientConfig::default()
        .serve_with_lifecycle(
            fallback_transport,
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
        )
        .await
    {
        Err(ClientInitializeError::LegacyFallbackFailed { discover, fallback }) => {
            assert!(
                matches!(
                    *discover,
                    ClientInitializeError::JsonRpcError(ref error)
                        if error.code == ErrorCode::METHOD_NOT_FOUND
                ),
                "expected discover METHOD_NOT_FOUND, got: {discover:?}"
            );
            match *fallback {
                ClientInitializeError::JsonRpcError(error) => {
                    assert_eq!(error.code, ErrorCode::INVALID_REQUEST);
                    assert_eq!(error.message, "not allowed");
                }
                other => {
                    panic!("expected fallback ClientInitializeError::JsonRpcError, got: {other:?}")
                }
            }
        }
        other => panic!("expected ClientInitializeError::LegacyFallbackFailed, got: {other:?}"),
    }
    assert_eq!(
        discover_calls.load(Ordering::SeqCst),
        1,
        "Auto lifecycle must probe server/discover before falling back"
    );
    assert_eq!(
        initialize_calls.load(Ordering::SeqCst),
        1,
        "Auto lifecycle must fall back to initialize after server/discover fails"
    );
    assert_eq!(
        store.len().await,
        0,
        "rejected fallback initialize must not persist any session"
    );
    assert!(
        fallback_session_manager
            .inner
            .sessions
            .read()
            .await
            .is_empty(),
        "rejected fallback initialize must not leave an in-memory session behind"
    );

    ct_fallback.cancel();
    server_fallback.await?;

    // Protocol-version mismatch with allow_stateless = false must also preserve UNSUPPORTED_PROTOCOL_VERSION.
    let ct_ver = CancellationToken::new();
    let (addr_ver, server_ver) = spawn_handler_server(
        ModernOnlyHandler::default,
        Some(store.clone()),
        Arc::new(RecordingSessionManager::default()),
        &ct_ver,
    );
    let mut ver_cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr_ver}/mcp"));
    ver_cfg.allow_stateless = false;
    let ver_transport = StreamableHttpClientTransport::from_config(ver_cfg);
    match ClientConfig::default()
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
        .serve(ver_transport)
        .await
    {
        Err(ClientInitializeError::JsonRpcError(error)) => {
            assert_eq!(error.code, ErrorCode::UNSUPPORTED_PROTOCOL_VERSION);
        }
        other => panic!(
            "expected ClientInitializeError::JsonRpcError(UNSUPPORTED_PROTOCOL_VERSION), got: {other:?}"
        ),
    }

    ct_ver.cancel();
    server_ver.await?;

    // Direct Transport usage: receiving a sessionless initialize error and calling close()
    // must honor transport cancellation without hanging.
    let ct_direct = CancellationToken::new();
    let (addr_direct, server_direct) = spawn_handler_server(
        RejectingInitializeHandler::default,
        Some(store.clone()),
        Arc::new(RecordingSessionManager::default()),
        &ct_direct,
    );
    let mut direct_cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr_direct}/mcp"));
    direct_cfg.allow_stateless = false;
    let mut direct_transport = StreamableHttpClientTransport::from_config(direct_cfg);
    let init_msg: ClientJsonRpcMessage = serde_json::from_str(INITIALIZE_BODY)?;
    direct_transport.send(init_msg).await?;
    let reply = direct_transport
        .receive()
        .await
        .expect("transport should yield initialize JSON-RPC error");
    assert!(
        matches!(reply, ServerJsonRpcMessage::Error(ref err) if err.error.code == ErrorCode::INVALID_REQUEST),
        "expected INVALID_REQUEST JSON-RPC error, got: {reply:?}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), direct_transport.close())
        .await
        .expect("Transport::close() must not hang after sessionless initialize error")?;

    ct_direct.cancel();
    server_direct.await?;
    Ok(())
}
