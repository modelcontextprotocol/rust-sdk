#![cfg(all(feature = "server", not(feature = "local")))]

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{NumberOrString, PingRequest, ProgressNotificationParam, ProgressToken, ServerRequest},
    service::{QuitReason, RequestContext, ServiceError, serve_directly_with_ct},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf},
    sync::{Notify, mpsc},
};
use tokio_util::sync::CancellationToken;

// Signal only once the service has actually read EOF, not when the test closes
// the remote write half. The handler can then enter the drain deterministically.
struct EofReader<R> {
    inner: R,
    eof: Arc<Notify>,
}

impl<R: AsyncRead + Unpin> AsyncRead for EofReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() == before {
            self.eof.notify_one();
        }
        result
    }
}

#[derive(Clone, Copy)]
enum PeerMessage {
    Notification,
    Request,
}

struct MessagingServer {
    started: Arc<Notify>,
    resume: Arc<Notify>,
    message: PeerMessage,
}

impl ServerHandler for MessagingServer {
    async fn ping(&self, context: RequestContext<RoleServer>) -> Result<(), ErrorData> {
        self.started.notify_one();
        self.resume.notified().await;
        let result = match self.message {
            PeerMessage::Notification => {
                context
                    .peer
                    .notify_progress(ProgressNotificationParam::new(
                        ProgressToken(NumberOrString::Number(7)),
                        1.0,
                    ))
                    .await
            }
            PeerMessage::Request => match context
                .peer
                .send_request(ServerRequest::PingRequest(PingRequest::default()))
                .await
            {
                Err(ServiceError::TransportClosed) => Ok(()),
                other => panic!("expected TransportClosed, got {other:?}"),
            },
        };
        result.map_err(|error| ErrorData::internal_error(error.to_string(), None))
    }
}

// Exercise messages queued after the drain starts and sends already in flight.
// In the latter case a one-byte output buffer holds the send pending until EOF
// or cancellation has been observed, then the remote starts reading again.
async fn drain_peer_message(
    message: PeerMessage,
    in_flight: bool,
    cancel: bool,
) -> anyhow::Result<()> {
    let (mut remote_write, server_read) = tokio::io::duplex(4096);
    let (server_write, mut remote_read) = tokio::io::duplex(1);
    let started = Arc::new(Notify::new());
    let eof = Arc::new(Notify::new());
    let resume = if !in_flight && !cancel {
        eof.clone()
    } else {
        Arc::new(Notify::new())
    };
    let service_token = CancellationToken::new();
    let server = serve_directly_with_ct::<RoleServer, _, _, _, _>(
        MessagingServer {
            started: started.clone(),
            resume: resume.clone(),
            message,
        },
        (
            EofReader {
                inner: server_read,
                eof: eof.clone(),
            },
            server_write,
        ),
        None,
        service_token.clone(),
    );
    remote_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
        .await?;
    tokio::time::timeout(Duration::from_secs(1), started.notified()).await?;
    let mut output = Vec::new();
    if in_flight {
        resume.notify_one();
        // A byte on the wire proves the service has dispatched the peer message.
        let first = tokio::time::timeout(Duration::from_secs(1), remote_read.read_u8()).await??;
        output.push(first);
    }
    if cancel {
        service_token.cancel();
        // Advance only once all runnable tasks have observed cancellation.
        tokio::time::sleep(Duration::from_millis(1)).await;
        if !in_flight {
            resume.notify_one();
        }
    } else {
        drop(remote_write);
        if in_flight {
            tokio::time::timeout(Duration::from_secs(1), eof.notified()).await?;
        }
    }

    let completed = tokio::time::timeout(Duration::from_secs(1), async {
        remote_read.read_to_end(&mut output).await?;
        // Check before consuming RunningService: its drop guard cancels the
        // externally supplied token even after the serve loop has finished.
        assert_eq!(service_token.is_cancelled(), cancel);
        Ok::<_, anyhow::Error>(server.waiting().await?)
    })
    .await;
    assert!(completed.is_ok(), "peer message blocked the response drain");
    let reason = completed.unwrap()?;
    assert!(matches!(
        (&reason, cancel),
        (QuitReason::Closed, false) | (QuitReason::Cancelled, true)
    ));
    let output = String::from_utf8(output)?;
    let messages: Vec<serde_json::Value> = output
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let expect_peer_message = in_flight || matches!(message, PeerMessage::Notification);
    assert_eq!(
        messages.len(),
        1 + usize::from(expect_peer_message),
        "{output}"
    );
    if expect_peer_message {
        match message {
            PeerMessage::Notification => {
                assert_eq!(messages[0]["method"], "notifications/progress");
                assert_eq!(messages[0]["params"]["progressToken"], 7);
            }
            PeerMessage::Request => assert_eq!(messages[0]["method"], "ping"),
        }
    }
    let response = messages.last().unwrap();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"], serde_json::json!({}));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn peer_messages_during_drain() -> anyhow::Result<()> {
    for cancel in [false, true] {
        for message in [PeerMessage::Notification, PeerMessage::Request] {
            for in_flight in [false, true] {
                drain_peer_message(message, in_flight, cancel).await?;
            }
        }
    }
    Ok(())
}

struct ConcurrentReplyServer {
    started: mpsc::Sender<()>,
    resume: Arc<Notify>,
}

impl ServerHandler for ConcurrentReplyServer {
    async fn ping(&self, _: RequestContext<RoleServer>) -> Result<(), ErrorData> {
        self.started.send(()).await.unwrap();
        self.resume.notified().await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn completed_replies_drain_after_eof() -> anyhow::Result<()> {
    let (mut remote_write, server_read) = tokio::io::duplex(4096);
    let (server_write, mut remote_read) = tokio::io::duplex(4096);
    let (started_tx, mut started_rx) = mpsc::channel(2);
    let eof = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let running = serve_directly_with_ct::<RoleServer, _, _, _, _>(
        ConcurrentReplyServer {
            started: started_tx,
            resume: resume.clone(),
        },
        (
            EofReader {
                inner: server_read,
                eof: eof.clone(),
            },
            server_write,
        ),
        None,
        CancellationToken::new(),
    );
    remote_write
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\
              {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
        )
        .await?;
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(1), started_rx.recv())
            .await?
            .expect("handler started");
    }
    drop(remote_write);
    tokio::time::timeout(Duration::from_secs(1), eof.notified()).await?;
    // Both handlers finish together, closing the response channel while it
    // still contains replies. A closed channel must not disable receiving them.
    resume.notify_waiters();
    let mut output = String::new();
    tokio::time::timeout(
        Duration::from_secs(6),
        remote_read.read_to_string(&mut output),
    )
    .await??;
    assert!(matches!(running.waiting().await?, QuitReason::Closed));
    let mut replies = output
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    replies.sort_by_key(|reply| reply["id"].as_u64());
    assert_eq!(
        replies,
        vec![
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": {}}),
        ]
    );
    Ok(())
}

struct ReplyServer;
impl ServerHandler for ReplyServer {}

async fn blocked_send_drain(server: impl ServerHandler, reason: &QuitReason) -> anyhow::Result<()> {
    let (mut remote_write, server_read) = tokio::io::duplex(4096);
    let (server_write, mut remote_read) = tokio::io::duplex(1);
    let service_token = CancellationToken::new();
    let running = serve_directly_with_ct::<RoleServer, _, _, _, _>(
        server,
        (server_read, server_write),
        None,
        service_token.clone(),
    );
    remote_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
        .await?;
    // Let a send acquire the writer, then keep it blocked across shutdown and
    // the drain deadline by retaining the read half without reading any more.
    tokio::time::timeout(Duration::from_secs(1), remote_read.read_u8()).await??;
    let started = tokio::time::Instant::now();
    let budget = match reason {
        QuitReason::Closed => {
            drop(remote_write);
            Duration::from_secs(5)
        }
        QuitReason::Cancelled => {
            service_token.cancel();
            Duration::from_secs(2)
        }
        _ => unreachable!("only EOF and cancellation enter the drain"),
    };
    let result = tokio::time::timeout(budget + Duration::from_secs(1), running.waiting()).await;
    assert!(result.is_ok(), "blocked send outlived the drain deadline");
    assert!(
        started.elapsed() >= budget,
        "send aborted before the drain deadline"
    );
    assert!(matches!(
        (result.unwrap()?, reason),
        (QuitReason::Closed, QuitReason::Closed) | (QuitReason::Cancelled, QuitReason::Cancelled)
    ));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn blocked_sends_respect_drain_deadline() -> anyhow::Result<()> {
    for reason in [QuitReason::Closed, QuitReason::Cancelled] {
        blocked_send_drain(ReplyServer, &reason).await?;
        let resume = Arc::new(Notify::new());
        resume.notify_one();
        blocked_send_drain(
            MessagingServer {
                started: Arc::new(Notify::new()),
                resume,
                message: PeerMessage::Notification,
            },
            &reason,
        )
        .await?;
    }
    Ok(())
}
