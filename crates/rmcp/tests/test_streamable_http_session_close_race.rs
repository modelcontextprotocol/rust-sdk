//! A worker can quit before the service finishes routing a request to it.
#![cfg(all(feature = "transport-streamable-http-server", not(feature = "local")))]

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::body::Body;
use futures::{FutureExt, Stream};
use http::{Method, Request, StatusCode};
use rmcp::{
    ServerHandler,
    model::{ClientJsonRpcMessage, InitializeRequestParams, ProtocolVersion, ServerJsonRpcMessage},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
        session::{
            RestoreOutcome, ServerSseMessage, SessionId, SessionManager, SessionState,
            SessionStore, SessionStoreError,
            local::{LocalSessionManager, SessionError, create_local_session},
        },
    },
};
use rstest::rstest;

const ID: &str = "closing-session";
const PING: &str = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
const NOTIFICATION: &str = r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#;

#[derive(Clone)]
struct Plain;
impl ServerHandler for Plain {}

#[derive(Debug, Clone, Copy)]
enum Race {
    WorkerQuit,
    RemovedAfterCheck,
    OtherError,
}

struct ClosingSessions {
    inner: LocalSessionManager,
    race: Race,
    stream_attempts: AtomicUsize,
}

impl SessionManager for ClosingSessions {
    type Error = <LocalSessionManager as SessionManager>::Error;
    type Transport = <LocalSessionManager as SessionManager>::Transport;

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        let present = self.inner.has_session(id).await?;
        // `OtherError` models a manager that still reports the session as present when
        // the stream fails for an unrelated reason.
        let present = present || matches!(self.race, Race::OtherError);
        if matches!(self.race, Race::RemovedAfterCheck) {
            self.inner.close_session(id).await?;
        }
        Ok(present)
    }

    fn is_session_gone(&self, error: &Self::Error) -> bool {
        self.inner.is_session_gone(error)
    }

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        self.inner.create_session().await
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        self.inner.initialize_session(id, message).await
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        self.inner.close_session(id).await
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        let attempt = self.stream_attempts.fetch_add(1, Ordering::Relaxed);
        assert!(attempt < 2, "a request must not be retried more than once");
        if matches!(self.race, Race::OtherError) {
            return Err(SessionError::Io(std::io::Error::other("stream failed")).into());
        }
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

fn request(method: Method, body: &'static str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri("http://localhost/mcp")
        .header("Host", "localhost")
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .header("Mcp-Protocol-Version", "2025-06-18")
        .header("Mcp-Session-Id", ID)
        .body(Body::from(body))
        .unwrap()
}

enum Store {
    Available,
    Missing,
    Failed,
}

#[async_trait::async_trait]
impl SessionStore for Store {
    async fn load(&self, id: &str) -> Result<Option<SessionState>, SessionStoreError> {
        assert_eq!(id, ID);
        // Give another request a chance to join this restore.
        tokio::task::yield_now().await;
        match self {
            Self::Available => Ok(Some(SessionState::new(
                InitializeRequestParams::default()
                    .with_protocol_version(ProtocolVersion::V_2025_06_18),
            ))),
            Self::Missing => Ok(None),
            Self::Failed => Err("store unavailable".into()),
        }
    }

    async fn store(&self, _: &str, _: &SessionState) -> Result<(), SessionStoreError> {
        unreachable!()
    }

    async fn delete(&self, _: &str) -> Result<(), SessionStoreError> {
        unreachable!()
    }
}

async fn service(
    race: Race,
    store: Option<Arc<dyn SessionStore>>,
) -> (
    StreamableHttpService<Plain, ClosingSessions>,
    Arc<ClosingSessions>,
) {
    let inner = LocalSessionManager::default();
    let (handle, worker) = create_local_session(ID, Default::default());
    inner.sessions.write().await.insert(ID.into(), handle);
    // Keep the dead handle until the test chooses to run close_session.
    drop(worker);
    let mut config = StreamableHttpServerConfig::default();
    config.session_store = store;
    let sessions = Arc::new(ClosingSessions {
        inner,
        race,
        stream_attempts: AtomicUsize::new(0),
    });
    let service = StreamableHttpService::new(|| Ok(Plain), sessions.clone(), config);
    (service, sessions)
}

#[rstest]
#[case::ping(Method::POST, PING)]
#[case::notification(Method::POST, NOTIFICATION)]
#[case::standalone(Method::GET, "")]
#[tokio::test]
async fn closed_session_returns_not_found(
    #[case] method: Method,
    #[case] body: &'static str,
    #[values(Race::WorkerQuit, Race::RemovedAfterCheck)] race: Race,
) {
    let (service, _) = service(race, None).await;
    let response = service.handle(request(method, body)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::ping(Method::POST, PING, StatusCode::OK)]
#[case::notification(Method::POST, NOTIFICATION, StatusCode::ACCEPTED)]
#[case::standalone(Method::GET, "", StatusCode::OK)]
#[tokio::test]
async fn removed_session_is_restored_before_retry(
    #[case] method: Method,
    #[case] body: &'static str,
    #[case] expected: StatusCode,
) {
    let (service, _) = service(Race::RemovedAfterCheck, Some(Arc::new(Store::Available))).await;
    let response = service.handle(request(method, body)).await;
    assert_eq!(response.status(), expected);
}

#[tokio::test]
async fn already_present_but_still_gone_returns_not_found() {
    // has_session reports the dead handle as absent, so the request tries a restore.
    // restore_session still finds the handle (its old worker's close_session has not
    // run) and must not replace it. The request runs once against it, gets "gone",
    // and does not restore again.
    let (service, sessions) = service(Race::WorkerQuit, Some(Arc::new(Store::Available))).await;
    let response = service.handle(request(Method::POST, PING)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(sessions.stream_attempts.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn next_request_can_restore_as_soon_as_the_dead_handle_is_removed() {
    let (service, sessions) = service(Race::WorkerQuit, Some(Arc::new(Store::Available))).await;
    let ping = service.handle(request(Method::POST, PING)).await;
    assert_eq!(ping.status(), StatusCode::NOT_FOUND);

    // Don't yield between cleanup and the next request. It must start a new
    // restore, even if the previous restore found the old handle in the map.
    sessions.close_session(&ID.into()).await.unwrap();
    let get = service.handle(request(Method::GET, "")).await;
    assert_eq!(get.status(), StatusCode::OK);
}

#[tokio::test]
async fn missing_store_entry_returns_not_found() {
    let (service, _) = service(Race::RemovedAfterCheck, Some(Arc::new(Store::Missing))).await;
    let response = service.handle(request(Method::POST, PING)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unrelated_stream_error_does_not_trigger_restore() {
    let (service, _) = service(Race::OtherError, Some(Arc::new(Store::Missing))).await;
    let response = service.handle(request(Method::POST, PING)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[rstest]
#[case::restored(Store::Available, StatusCode::OK)]
#[case::missing(Store::Missing, StatusCode::NOT_FOUND)]
#[case::failed(Store::Failed, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn concurrent_requests_share_the_restore_result(
    #[case] store: Store,
    #[case] expected: StatusCode,
) {
    let (service, _) = service(Race::RemovedAfterCheck, Some(Arc::new(store))).await;
    let (ping, get) = tokio::join!(
        service.handle(request(Method::POST, PING)),
        service.handle(request(Method::GET, "")),
    );
    assert_eq!(ping.status(), expected);
    assert_eq!(get.status(), expected);
}

#[tokio::test]
async fn cancelling_a_restore_wakes_waiters_and_allows_a_new_restore() {
    let (service, _) = service(Race::RemovedAfterCheck, Some(Arc::new(Store::Available))).await;
    let mut first = Box::pin(service.handle(request(Method::POST, PING)));
    let mut waiter = Box::pin(service.handle(request(Method::GET, "")));
    // Stop the first request in Store::load and join its restore from the GET.
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut waiter).is_pending());
    drop(first);
    let response = waiter.now_or_never().expect("waiter still blocked");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let next = service.handle(request(Method::GET, "")).await;
    assert_eq!(next.status(), StatusCode::OK);
}

mod real_manager {
    //! The same situation without a wrapping manager: the real `LocalSessionManager`
    //! holds a dead handle whose owner has not run `close_session` yet, and a session
    //! store knows the session.
    use super::*;

    async fn local_service(
        store: Arc<dyn SessionStore>,
    ) -> (
        StreamableHttpService<Plain, LocalSessionManager>,
        Arc<LocalSessionManager>,
    ) {
        let manager = Arc::new(LocalSessionManager::default());
        let (handle, worker) = create_local_session(ID, Default::default());
        manager.sessions.write().await.insert(ID.into(), handle);
        drop(worker);
        let mut config = StreamableHttpServerConfig::default();
        config.session_store = Some(store);
        let service = StreamableHttpService::new(|| Ok(Plain), manager.clone(), config);
        (service, manager)
    }

    #[rstest]
    #[case::ping(Method::POST, PING)]
    #[case::notification(Method::POST, NOTIFICATION)]
    #[case::standalone(Method::GET, "")]
    #[tokio::test]
    async fn terminated_but_still_mapped_session_is_not_found_not_an_internal_error(
        #[case] method: Method,
        #[case] body: &'static str,
    ) {
        let (service, manager) = local_service(Arc::new(Store::Available)).await;
        let response = service.handle(request(method, body)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // The dead handle is still owned by its pending close_session.
        assert!(
            manager
                .sessions
                .read()
                .await
                .contains_key(&SessionId::from(ID))
        );
    }
}
