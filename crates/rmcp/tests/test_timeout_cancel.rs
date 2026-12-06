#![cfg(all(feature = "server", not(feature = "local")))]

use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use rmcp::{
    ServerHandler, ServiceError,
    model::{JsonRpcMessage, ServerRequest},
    service::{PeerRequestOptions, RoleServer, RxJsonRpcMessage, TxJsonRpcMessage, serve_directly},
    transport::Transport,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::Notify,
};

const REQUEST_TIMEOUT: Duration = Duration::from_millis(50);
const DEADLINE: Duration = Duration::from_secs(5);

fn timeout_options() -> [PeerRequestOptions; 4] {
    [
        PeerRequestOptions::with_timeout(REQUEST_TIMEOUT),
        PeerRequestOptions::with_timeout(REQUEST_TIMEOUT).reset_timeout_on_progress(),
        PeerRequestOptions::no_options().with_max_total_timeout(REQUEST_TIMEOUT),
        PeerRequestOptions::with_timeout(DEADLINE)
            .reset_timeout_on_progress()
            .with_max_total_timeout(REQUEST_TIMEOUT),
    ]
}

struct TestServer;
impl ServerHandler for TestServer {}

struct StalledCancellation {
    started: Arc<Notify>,
    sends: Arc<AtomicUsize>,
    requests: Arc<Notify>,
}

impl Transport<RoleServer> for StalledCancellation {
    type Error = Infallible;

    fn send(
        &mut self,
        message: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let started = self.started.clone();
        if matches!(&message, JsonRpcMessage::Notification(_)) {
            self.sends.fetch_add(1, Ordering::SeqCst);
        } else {
            self.requests.notify_one();
        }
        async move {
            if matches!(message, JsonRpcMessage::Notification(_)) {
                started.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        std::future::pending().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[tokio::test]
async fn timeout_returns_when_cancellation_send_stalls() {
    for options in timeout_options() {
        let started = Arc::new(Notify::new());
        let service = serve_directly::<RoleServer, _, _, _, _>(
            TestServer,
            StalledCancellation {
                started: started.clone(),
                sends: Default::default(),
                requests: Default::default(),
            },
            None,
        );
        let handle = service
            .send_request_with_option(ServerRequest::PingRequest(Default::default()), options)
            .await
            .unwrap();

        let result = tokio::time::timeout(DEADLINE, handle.await_response()).await;
        assert!(
            matches!(result, Ok(Err(ServiceError::Timeout { timeout })) if timeout == REQUEST_TIMEOUT),
            "request did not return its configured timeout while cancellation was stalled: {result:?}"
        );
        tokio::time::timeout(DEADLINE, started.notified())
            .await
            .expect("cancellation send never started");
    }
}

#[tokio::test]
async fn timeout_returns_when_async_rw_cancellation_is_backpressured() {
    for options in timeout_options() {
        let (transport, remote) = tokio::io::duplex(1);
        let service = serve_directly::<RoleServer, _, _, _, _>(TestServer, transport, None);
        let handle = service
            .send_request_with_option(ServerRequest::PingRequest(Default::default()), options)
            .await
            .unwrap();

        // Drain the request, but keep the remote end open without reading the
        // cancellation. Its frame cannot fit in the one-byte write buffer.
        let mut remote = BufReader::new(remote);
        let mut request = String::new();
        tokio::time::timeout(DEADLINE, remote.read_line(&mut request))
            .await
            .unwrap()
            .unwrap();
        assert!(request.contains("\"method\":\"ping\""));

        let result = tokio::time::timeout(DEADLINE, handle.await_response()).await;
        assert!(
            matches!(result, Ok(Err(ServiceError::Timeout { timeout })) if timeout == REQUEST_TIMEOUT),
            "request did not return its configured timeout while cancellation was backpressured: {result:?}"
        );
        // Unblock the writer and verify the cancellation was not aborted midway.
        let mut cancellation = String::new();
        tokio::time::timeout(DEADLINE, remote.read_line(&mut cancellation))
            .await
            .unwrap()
            .unwrap();
        let notification: serde_json::Value = serde_json::from_str(&cancellation).unwrap();
        assert_eq!(notification["method"], "notifications/cancelled");
    }
}

#[tokio::test]
async fn timeout_cancellation_reaches_a_writable_peer() {
    for options in timeout_options() {
        let expected_reason = if options.timeout == Some(REQUEST_TIMEOUT) {
            "request timeout"
        } else {
            "maximum total timeout exceeded"
        };
        let (transport, remote) = tokio::io::duplex(4096);
        let service = serve_directly::<RoleServer, _, _, _, _>(TestServer, transport, None);
        let handle = service
            .send_request_with_option(ServerRequest::PingRequest(Default::default()), options)
            .await
            .unwrap();
        let id = handle.id.clone();
        let result = tokio::time::timeout(DEADLINE, handle.await_response()).await;
        assert!(
            matches!(result, Ok(Err(ServiceError::Timeout { timeout })) if timeout == REQUEST_TIMEOUT)
        );

        let mut remote = BufReader::new(remote);
        let mut line = String::new();
        tokio::time::timeout(DEADLINE, remote.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        line.clear();
        tokio::time::timeout(DEADLINE, remote.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let notification: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(notification["method"], "notifications/cancelled");
        assert_eq!(
            notification["params"]["requestId"],
            serde_json::to_value(id).unwrap()
        );
        assert_eq!(notification["params"]["reason"], expected_reason);
    }
}

#[tokio::test(start_paused = true)]
async fn repeated_timeouts_bound_stalled_cancellation_writes() {
    let started = Arc::new(Notify::new());
    let sends = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Notify::new());
    let service = serve_directly::<RoleServer, _, _, _, _>(
        TestServer,
        StalledCancellation {
            started: started.clone(),
            sends: sends.clone(),
            requests: requests.clone(),
        },
        None,
    );
    for i in 0..1056 {
        let options = PeerRequestOptions::with_timeout(Duration::from_millis(20));
        let handle = service
            .send_request_with_option(ServerRequest::PingRequest(Default::default()), options)
            .await
            .unwrap();
        tokio::time::timeout(DEADLINE, requests.notified())
            .await
            .unwrap();
        let result = tokio::time::timeout(DEADLINE, handle.await_response()).await;
        assert!(matches!(result, Ok(Err(ServiceError::Timeout { .. }))));
        if i == 0 {
            tokio::time::timeout(DEADLINE, started.notified())
                .await
                .unwrap();
        }
    }
    // The next request is a FIFO barrier for the final queued cancellation.
    let _handle = service
        .send_request_with_option(
            ServerRequest::PingRequest(Default::default()),
            PeerRequestOptions::no_options(),
        )
        .await
        .unwrap();
    tokio::time::timeout(DEADLINE, requests.notified())
        .await
        .unwrap();
    assert_eq!(
        sends.load(Ordering::SeqCst),
        1024,
        "stalled cancellation writes did not match the timeout cancellation bound"
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_timeouts_cancel_every_request() {
    for options in timeout_options() {
        let (transport, remote) = tokio::io::duplex(65536);
        let service = serve_directly::<RoleServer, _, _, _, _>(TestServer, transport, None);
        let mut handles = Vec::new();
        for _ in 0..8 {
            // PeerRequestOptions is not Clone.
            let mut request_options = PeerRequestOptions::no_options();
            request_options.timeout = options.timeout;
            request_options.max_total_timeout = options.max_total_timeout;
            request_options.reset_timeout_on_progress = options.reset_timeout_on_progress;
            handles.push(
                service
                    .send_request_with_option(
                        ServerRequest::PingRequest(Default::default()),
                        request_options,
                    )
                    .await
                    .unwrap(),
            );
        }
        let ids: std::collections::HashSet<_> = handles.iter().map(|h| h.id.clone()).collect();
        let results = tokio::time::timeout(
            DEADLINE,
            futures::future::join_all(handles.into_iter().map(|h| h.await_response())),
        )
        .await
        .unwrap();
        assert!(results.iter().all(
            |r| matches!(r, Err(ServiceError::Timeout { timeout }) if *timeout == REQUEST_TIMEOUT)
        ));
        let mut remote = BufReader::new(remote);
        let mut cancelled = std::collections::HashSet::new();
        let _ = tokio::time::timeout(DEADLINE, async {
            while cancelled.len() < ids.len() {
                let mut line = String::new();
                remote.read_line(&mut line).await.unwrap();
                let message: serde_json::Value = serde_json::from_str(&line).unwrap();
                if message["method"] == "notifications/cancelled" {
                    cancelled.insert(
                        serde_json::from_value(message["params"]["requestId"].clone()).unwrap(),
                    );
                }
            }
        })
        .await;
        assert_eq!(
            cancelled, ids,
            "concurrent timeouts lost cancellation notifications"
        );
    }
}

#[cfg(feature = "client")]
mod client {
    use rmcp::{
        RoleClient,
        model::{CallToolRequestParams, ClientRequest, RequestId, ServerConfig},
    };
    use tokio::sync::mpsc;

    use super::*;

    struct StalledClientCancellation {
        sent: mpsc::UnboundedSender<TxJsonRpcMessage<RoleClient>>,
        incoming: mpsc::UnboundedReceiver<RxJsonRpcMessage<RoleClient>>,
    }

    impl Transport<RoleClient> for StalledClientCancellation {
        type Error = Infallible;

        fn send(
            &mut self,
            message: TxJsonRpcMessage<RoleClient>,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
            let cancelled = matches!(&message, JsonRpcMessage::Notification(_));
            self.sent.send(message).unwrap();
            async move {
                if cancelled {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }

        async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
            self.incoming.recv().await
        }

        async fn close(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_requests_do_not_remain_associated() {
        let (sent, mut output) = mpsc::unbounded_channel();
        let (input, incoming) = mpsc::unbounded_channel();
        let service = serve_directly::<RoleClient, _, _, _, _>(
            (),
            StalledClientCancellation { sent, incoming },
            Some(ServerConfig::default().into()),
        );
        for options in timeout_options() {
            let handle = service
                .send_request_with_option(ClientRequest::PingRequest(Default::default()), options)
                .await
                .unwrap();
            while !matches!(output.recv().await, Some(JsonRpcMessage::Request(_))) {}
            assert!(matches!(
                handle.await_response().await,
                Err(ServiceError::Timeout { .. })
            ));
            input
                .send(JsonRpcMessage::request(
                    ServerRequest::ListRootsRequest(Default::default()),
                    RequestId::Number(9000),
                ))
                .unwrap();
            let reply = tokio::time::timeout(DEADLINE, async {
                loop {
                    let message = output.recv().await.unwrap();
                    if !matches!(message, JsonRpcMessage::Notification(_)) {
                        break message;
                    }
                }
            })
            .await
            .unwrap();
            assert!(
                matches!(reply, JsonRpcMessage::Error(ref error)
                if error.id == Some(RequestId::Number(9000)) && error.error.code == rmcp::model::ErrorCode::INVALID_PARAMS),
                "timed-out request still counted as pending: {reply:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn saturated_timeout_cancellations_do_not_limit_abandonment() {
        let (sent, mut output) = mpsc::unbounded_channel();
        let (_input, incoming) = mpsc::unbounded_channel();
        let service = serve_directly::<RoleClient, _, _, _, _>(
            (),
            StalledClientCancellation { sent, incoming },
            None,
        );
        // Leave every timeout cancellation slot occupied by a pending write.
        for _ in 0..1024 {
            let handle = service
                .send_request_with_option(
                    ClientRequest::PingRequest(Default::default()),
                    PeerRequestOptions::with_timeout(REQUEST_TIMEOUT),
                )
                .await
                .unwrap();
            while !matches!(output.recv().await, Some(JsonRpcMessage::Request(_))) {}
            assert!(matches!(
                handle.await_response().await,
                Err(ServiceError::Timeout { .. })
            ));
        }
        let mut calls = Vec::new();
        let mut ids = std::collections::HashSet::new();
        for _ in 0..3 {
            let mut call = Box::pin(service.call_tool(CallToolRequestParams::new("wait")));
            assert!(futures::poll!(&mut call).is_pending());
            loop {
                if let Some(JsonRpcMessage::Request(request)) = output.recv().await {
                    ids.insert(request.id);
                    break;
                }
            }
            calls.push(call);
        }
        drop(calls);
        let mut cancelled = std::collections::HashSet::new();
        let _ = tokio::time::timeout(DEADLINE, async {
            while cancelled.len() < ids.len() {
                if let Some(JsonRpcMessage::Notification(notification)) = output.recv().await {
                    let notification: rmcp::model::CancelledNotification =
                        notification.notification.try_into().unwrap();
                    if let Some(id) = notification.params.request_id
                        && ids.contains(&id)
                    {
                        cancelled.insert(id);
                    }
                }
            }
        })
        .await;
        assert_eq!(
            cancelled, ids,
            "timeout limit dropped abandonment cancellations"
        );
    }
}

#[cfg(feature = "client")]
#[tokio::test(start_paused = true)]
async fn retargeted_handle_preserves_other_waiters() {
    use rmcp::{
        RoleClient,
        model::{ClientRequest, ServerConfig},
    };
    use tokio::io::AsyncWriteExt;

    for swap_receivers in [false, true] {
        for options in timeout_options() {
            let (io_a, remote_a) = tokio::io::duplex(4096);
            let (io_b, remote_b) = tokio::io::duplex(4096);
            let service_a = serve_directly::<RoleClient, _, _, _, _>(
                (),
                io_a,
                Some(ServerConfig::default().into()),
            );
            let service_b = serve_directly::<RoleClient, _, _, _, _>(
                (),
                io_b,
                Some(ServerConfig::default().into()),
            );
            let mut first = service_a
                .send_request_with_option(ClientRequest::PingRequest(Default::default()), options)
                .await
                .unwrap();
            let mut second = service_b
                .send_request_with_option(
                    ClientRequest::PingRequest(Default::default()),
                    PeerRequestOptions::no_options(),
                )
                .await
                .unwrap();
            assert_eq!(first.id, second.id);
            let id = first.id.clone();
            let mut remote_a = BufReader::new(remote_a);
            let mut remote_b = BufReader::new(remote_b);
            remote_a.read_line(&mut String::new()).await.unwrap();
            remote_b.read_line(&mut String::new()).await.unwrap();
            first.peer = service_b.peer().clone();
            first.id = rmcp::model::RequestId::Number(9000);
            if swap_receivers {
                std::mem::swap(&mut first.rx, &mut second.rx);
            }
            let (ready, waiting) = tokio::sync::oneshot::channel();
            let survivor = tokio::spawn(async move {
                ready.send(()).unwrap();
                second.await_response().await
            });
            waiting.await.unwrap();
            assert!(matches!(
                tokio::time::timeout(DEADLINE, first.await_response()).await,
                Ok(Err(ServiceError::Timeout { timeout })) if timeout == REQUEST_TIMEOUT
            ));

            // Observe the original responder pool before any ping response or
            // shutdown can remove it. A transferred receiver is still pending.
            remote_a
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9001,\"method\":\"roots/list\"}\n")
                .await
                .unwrap();
            let reply = tokio::time::timeout(DEADLINE, async {
                loop {
                    let mut line = String::new();
                    remote_a.read_line(&mut line).await.unwrap();
                    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if reply["id"] == 9001 {
                        break reply;
                    }
                }
            })
            .await
            .unwrap();
            if swap_receivers {
                assert!(
                    reply["result"].is_object(),
                    "retargeted handle lost transferred request association: {reply}"
                );
            } else {
                assert_eq!(
                    reply["error"]["code"], -32602,
                    "retargeted handle left original request pending: {reply}"
                );
            }
            let remote = if swap_receivers {
                &mut remote_a
            } else {
                &mut remote_b
            };
            let response = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}});
            remote
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
            let result = tokio::time::timeout(DEADLINE, survivor).await.unwrap();
            assert!(
                matches!(result, Ok(Ok(_))),
                "retargeted handle closed another live waiter (swapped: {swap_receivers}): {result:?}"
            );
            service_a.cancel().await.unwrap();
            service_b.cancel().await.unwrap();
        }
    }
}
