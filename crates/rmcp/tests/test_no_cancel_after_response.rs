#![cfg(all(feature = "client", not(feature = "local")))]

use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

use rmcp::{
    ClientHandler, ServiceError,
    model::{
        ClientNotification, ClientRequest, ErrorData, JsonRpcMessage, RequestId, ServerResult,
    },
    service::{PeerRequestOptions, RoleClient, RxJsonRpcMessage, TxJsonRpcMessage, serve_directly},
    transport::Transport,
};
use tokio::sync::{Notify, mpsc};

const REQUEST_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
enum TraceEvent {
    SentRequest(RequestId),
    SentCancel(RequestId),
    ReadResponse(RequestId),
}

struct TestClient;
impl ClientHandler for TestClient {}

struct RecordingTransport {
    rx: mpsc::UnboundedReceiver<RxJsonRpcMessage<RoleClient>>,
    trace: Arc<Mutex<Vec<TraceEvent>>>,
    sent_request: Arc<Notify>,
    sent_cancel: Arc<Notify>,
    read_response: Arc<Notify>,
}

impl Transport<RoleClient> for RecordingTransport {
    type Error = Infallible;

    fn send(
        &mut self,
        message: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let mut trace = self.trace.lock().unwrap();
        match &message {
            JsonRpcMessage::Request(req) => {
                trace.push(TraceEvent::SentRequest(req.id.clone()));
                self.sent_request.notify_one();
            }
            JsonRpcMessage::Notification(notif) => {
                if let ClientNotification::CancelledNotification(cancelled) = &notif.notification
                    && let Some(id) = &cancelled.params.request_id
                {
                    trace.push(TraceEvent::SentCancel(id.clone()));
                    self.sent_cancel.notify_one();
                }
            }
            _ => {}
        }
        async { Ok(()) }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        let msg = self.rx.recv().await?;
        let mut trace = self.trace.lock().unwrap();
        match &msg {
            JsonRpcMessage::Response(resp) => {
                trace.push(TraceEvent::ReadResponse(resp.id.clone()));
                self.read_response.notify_one();
            }
            JsonRpcMessage::Error(err) => {
                if let Some(id) = &err.id {
                    trace.push(TraceEvent::ReadResponse(id.clone()));
                    self.read_response.notify_one();
                }
            }
            _ => {}
        }
        Some(msg)
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn timeout_options() -> [PeerRequestOptions; 3] {
    [
        PeerRequestOptions::with_timeout(REQUEST_TIMEOUT),
        PeerRequestOptions::with_timeout(REQUEST_TIMEOUT).reset_timeout_on_progress(),
        PeerRequestOptions::no_options().with_max_total_timeout(REQUEST_TIMEOUT),
    ]
}

fn make_reply(id: RequestId, as_error: bool) -> RxJsonRpcMessage<RoleClient> {
    if as_error {
        JsonRpcMessage::error(ErrorData::internal_error("boom", None), Some(id))
    } else {
        JsonRpcMessage::response(ServerResult::empty(()), id)
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_does_not_cancel_a_request_whose_response_was_read() {
    for as_error in [false, true] {
        for trial in 0..40 {
            for options in timeout_options() {
                let (tx, rx) = mpsc::unbounded_channel();
                let trace = Arc::new(Mutex::new(Vec::new()));
                let sent_request = Arc::new(Notify::new());
                let sent_cancel = Arc::new(Notify::new());
                let read_response = Arc::new(Notify::new());

                let service = serve_directly::<RoleClient, _, _, _, _>(
                    TestClient,
                    RecordingTransport {
                        rx,
                        trace: trace.clone(),
                        sent_request: sent_request.clone(),
                        sent_cancel: sent_cancel.clone(),
                        read_response: read_response.clone(),
                    },
                    None,
                );

                let handle = service
                    .send_request_with_option(
                        ClientRequest::PingRequest(Default::default()),
                        options,
                    )
                    .await
                    .unwrap();
                let req_id = handle.id.clone();

                sent_request.notified().await;

                // Schedule the reply to arrive at the exact same instant as the timeout.
                let reply_tx = tx.clone();
                let reply_id = req_id.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(REQUEST_TIMEOUT).await;
                    let _ = reply_tx.send(make_reply(reply_id, as_error));
                });

                let _ = handle.await_response().await;
                // Let the service loop drain any queued cancellation or reply.
                for _ in 0..5 {
                    tokio::task::yield_now().await;
                }
                drop(tx);
                let _ = service.cancel().await;

                let events = trace.lock().unwrap();
                let read_pos = events
                    .iter()
                    .position(|e| e == &TraceEvent::ReadResponse(req_id.clone()));
                let cancel_pos = events
                    .iter()
                    .position(|e| e == &TraceEvent::SentCancel(req_id.clone()));

                if let (Some(r), Some(c)) = (read_pos, cancel_pos) {
                    assert!(
                        c < r,
                        "trial {trial} (as_error={as_error}): sent cancellation after reading response: {events:?}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn cancel_after_the_response_was_read_sends_nothing() {
    for as_error in [false, true] {
        let (tx, rx) = mpsc::unbounded_channel();
        let trace = Arc::new(Mutex::new(Vec::new()));
        let sent_request = Arc::new(Notify::new());
        let sent_cancel = Arc::new(Notify::new());
        let read_response = Arc::new(Notify::new());

        let service = serve_directly::<RoleClient, _, _, _, _>(
            TestClient,
            RecordingTransport {
                rx,
                trace: trace.clone(),
                sent_request: sent_request.clone(),
                sent_cancel: sent_cancel.clone(),
                read_response: read_response.clone(),
            },
            None,
        );

        let handle = service
            .send_cancellable_request(
                ClientRequest::PingRequest(Default::default()),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        let req_id = handle.id.clone();

        sent_request.notified().await;
        tx.send(make_reply(req_id.clone(), as_error)).unwrap();
        read_response.notified().await;
        // Let the service loop finish processing the response before cancelling.
        tokio::task::yield_now().await;

        handle
            .cancel(Some("too late".to_owned()))
            .await
            .expect("cancel should succeed without sending");

        drop(tx);
        let _ = service.cancel().await;

        let events = trace.lock().unwrap();
        assert!(
            !events.contains(&TraceEvent::SentCancel(req_id)),
            "as_error={as_error}: sent cancellation after response was already read: {events:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_cancels_a_request_that_is_still_pending() {
    for options in timeout_options() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let trace = Arc::new(Mutex::new(Vec::new()));
        let sent_request = Arc::new(Notify::new());
        let sent_cancel = Arc::new(Notify::new());
        let read_response = Arc::new(Notify::new());

        let service = serve_directly::<RoleClient, _, _, _, _>(
            TestClient,
            RecordingTransport {
                rx,
                trace: trace.clone(),
                sent_request: sent_request.clone(),
                sent_cancel: sent_cancel.clone(),
                read_response: read_response.clone(),
            },
            None,
        );

        let handle = service
            .send_request_with_option(ClientRequest::PingRequest(Default::default()), options)
            .await
            .unwrap();
        let req_id = handle.id.clone();

        sent_request.notified().await;
        let res = handle.await_response().await;
        assert!(
            matches!(res, Err(ServiceError::Timeout { timeout }) if timeout == REQUEST_TIMEOUT),
            "expected timeout error, got {res:?}"
        );

        tokio::time::timeout(Duration::from_secs(1), sent_cancel.notified())
            .await
            .expect("expected cancellation notification for still-pending request");

        let _ = service.cancel().await;
        let events = trace.lock().unwrap();
        assert!(
            events.contains(&TraceEvent::SentCancel(req_id)),
            "missing cancellation for pending request: {events:?}"
        );
    }
}

#[tokio::test]
async fn cancel_after_stringified_numeric_response_id_sends_nothing() {
    for as_error in [false, true] {
        let (tx, rx) = mpsc::unbounded_channel();
        let trace = Arc::new(Mutex::new(Vec::new()));
        let sent_request = Arc::new(Notify::new());
        let sent_cancel = Arc::new(Notify::new());
        let read_response = Arc::new(Notify::new());

        let service = serve_directly::<RoleClient, _, _, _, _>(
            TestClient,
            RecordingTransport {
                rx,
                trace: trace.clone(),
                sent_request: sent_request.clone(),
                sent_cancel: sent_cancel.clone(),
                read_response: read_response.clone(),
            },
            None,
        );

        let handle = service
            .send_cancellable_request(
                ClientRequest::PingRequest(Default::default()),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        let req_id = handle.id.clone();

        sent_request.notified().await;
        let string_id = RequestId::String(req_id.to_string().into());
        tx.send(make_reply(string_id, as_error)).unwrap();
        read_response.notified().await;
        tokio::task::yield_now().await;

        handle
            .cancel(Some("too late".to_owned()))
            .await
            .expect("cancel should succeed without sending");

        drop(tx);
        let _ = service.cancel().await;

        let events = trace.lock().unwrap();
        assert!(
            !events.contains(&TraceEvent::SentCancel(req_id)),
            "as_error={as_error}: sent cancellation after stringified numeric response ID was read: {events:?}"
        );
    }
}

#[tokio::test]
async fn string_cancel_does_not_suppress_numeric_request_cancel() {
    let (tx, rx) = mpsc::unbounded_channel();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let sent_request = Arc::new(Notify::new());
    let sent_cancel = Arc::new(Notify::new());
    let read_response = Arc::new(Notify::new());

    let service = serve_directly::<RoleClient, _, _, _, _>(
        TestClient,
        RecordingTransport {
            rx,
            trace: trace.clone(),
            sent_request: sent_request.clone(),
            sent_cancel: sent_cancel.clone(),
            read_response: read_response.clone(),
        },
        None,
    );

    let handle = service
        .send_cancellable_request(
            ClientRequest::PingRequest(Default::default()),
            PeerRequestOptions::no_options(),
        )
        .await
        .unwrap();
    let req_id = handle.id.clone();

    sent_request.notified().await;

    // A public cancellation with a stringified ID ("0") must not clear the
    // numeric in-flight entry (0) because cancellation matching is exact.
    let string_id = RequestId::String(req_id.to_string().into());
    service
        .notify_cancelled(rmcp::model::CancelledNotificationParam::new(
            Some(string_id),
            Some("wrong id type".to_owned()),
        ))
        .await
        .expect("public string cancel should send");

    handle
        .cancel(Some("real cancel".to_owned()))
        .await
        .expect("numeric cancel should still send");

    drop(tx);
    let _ = service.cancel().await;

    let events = trace.lock().unwrap();
    assert!(
        events.contains(&TraceEvent::SentCancel(req_id)),
        "numeric request cancel was suppressed by string cancel: {events:?}"
    );
}
