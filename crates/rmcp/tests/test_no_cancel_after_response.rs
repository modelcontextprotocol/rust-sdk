#![cfg(not(feature = "local"))]
//! A client does not cancel a request whose response it has already read.
//!
//! `notifications/cancelled` may only reference a request its sender believes
//! is still in progress. Once the service loop has read the response, the
//! client knows the request is over, so a timeout that fires at that moment,
//! or a late `RequestHandle::cancel`, must send nothing.
//!
//! The client runs on a transport that records, in order, what the service
//! loop reads from it and what the loop hands to it for sending.
//!
//! Which of a response and a queued cancellation the loop takes first is the
//! choice of its `select!`, so a test cannot force that order from outside.
//! The timeout test therefore repeats the coincidence and checks every trial,
//! whichever way it went. The loop's side of the order "response first" is
//! tested without chance in `cancel_after_the_response_was_read_sends_nothing`.

use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

use rmcp::{
    ErrorData, RoleClient,
    model::{
        CallToolRequest, CallToolRequestParams, CallToolResult, ClientJsonRpcMessage,
        ClientNotification, ClientRequest, JsonRpcMessage, RequestId, ServerJsonRpcMessage,
        ServerResult,
    },
    service::{PeerRequestOptions, RunningService, ServiceError, serve_directly},
    transport::Transport,
};
use tokio::sync::{Notify, mpsc};

const TIMEOUT: Duration = Duration::from_millis(100);
/// Watchdog for a test's response, cancellation and synchronization waits, so
/// that a regression fails and does not hang.
const WAIT: Duration = Duration::from_secs(5);

async fn within<T>(step: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, step)
        .await
        .expect("the step must finish")
}

/// The timers of `RequestHandle::await_response`.
#[derive(Debug, Clone, Copy)]
enum Timer {
    Timeout,
    IdleTimeout,
    MaxTotalTimeout,
}

impl Timer {
    const ALL: [Timer; 3] = [Timer::Timeout, Timer::IdleTimeout, Timer::MaxTotalTimeout];

    fn options(self) -> PeerRequestOptions {
        match self {
            Timer::Timeout => PeerRequestOptions::with_timeout(TIMEOUT),
            Timer::IdleTimeout => {
                PeerRequestOptions::with_timeout(TIMEOUT).reset_timeout_on_progress()
            }
            Timer::MaxTotalTimeout => {
                PeerRequestOptions::no_options().with_max_total_timeout(TIMEOUT)
            }
        }
    }
}

/// What the client's service loop did on its transport.
#[derive(Debug, Clone, PartialEq)]
enum Wire {
    /// Handed a request to the transport.
    Request(RequestId),
    /// Handed `notifications/cancelled` for this request to the transport.
    Cancelled(RequestId),
    /// Read the result or error response to this request.
    Response(RequestId),
}

#[derive(Clone, Default)]
struct WireLog {
    events: Arc<Mutex<Vec<Wire>>>,
    response_read: Arc<Notify>,
}

impl WireLog {
    fn push(&self, event: Wire) {
        self.events.lock().unwrap().push(event);
    }

    fn events(&self) -> Vec<Wire> {
        self.events.lock().unwrap().clone()
    }

    fn record_sent(&self, item: &ClientJsonRpcMessage) {
        match item {
            JsonRpcMessage::Request(request) => self.push(Wire::Request(request.id.clone())),
            JsonRpcMessage::Notification(notification) => {
                if let ClientNotification::CancelledNotification(cancelled) =
                    &notification.notification
                    && let Some(id) = &cancelled.params.request_id
                {
                    self.push(Wire::Cancelled(id.clone()));
                }
            }
            _ => {}
        }
    }
}

struct RecordingTransport {
    to_server: mpsc::UnboundedSender<ClientJsonRpcMessage>,
    from_server: mpsc::UnboundedReceiver<ServerJsonRpcMessage>,
    log: WireLog,
}

impl Transport<RoleClient> for RecordingTransport {
    type Error = Infallible;

    fn send(
        &mut self,
        item: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.log.record_sent(&item);
        let _ = self.to_server.send(item);
        std::future::ready(Ok(()))
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        let message = self.from_server.recv().await?;
        let id = match &message {
            JsonRpcMessage::Response(response) => Some(response.id.clone()),
            JsonRpcMessage::Error(error) => error.id.clone(),
            _ => None,
        };
        if let Some(id) = id {
            self.log.push(Wire::Response(id));
            self.log.response_read.notify_one();
        }
        Some(message)
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum Answer {
    Result,
    Error,
    /// A result whose id is the request's numeric id written as a string.
    ResultWithStringId,
}

impl Answer {
    /// The id the server puts on its answer to the request `id`.
    fn response_id(self, id: RequestId) -> RequestId {
        match (self, id) {
            (Answer::ResultWithStringId, RequestId::Number(n)) => {
                RequestId::String(n.to_string().into())
            }
            (_, id) => id,
        }
    }
}

/// A client connected to a server that answers every request `delay` after
/// receiving it.
fn client_of_answering_server(
    delay: Duration,
    answer: Answer,
) -> (RunningService<RoleClient, ()>, WireLog) {
    let (to_server, mut requests) = mpsc::unbounded_channel();
    let (responses, from_server) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(message) = requests.recv().await {
            let JsonRpcMessage::Request(request) = message else {
                continue;
            };
            tokio::time::sleep(delay).await;
            let id = answer.response_id(request.id);
            let response = match answer {
                Answer::Result | Answer::ResultWithStringId => ServerJsonRpcMessage::response(
                    ServerResult::CallToolResult(CallToolResult::success(vec![])),
                    id,
                ),
                Answer::Error => ServerJsonRpcMessage::error(
                    ErrorData::internal_error("tool failed", None),
                    Some(id),
                ),
            };
            if responses.send(response).is_err() {
                break;
            }
        }
    });
    let log = WireLog::default();
    let transport = RecordingTransport {
        to_server,
        from_server,
        log: log.clone(),
    };
    let client = serve_directly::<RoleClient, _, _, _, _>((), transport, None);
    (client, log)
}

fn tool_call() -> ClientRequest {
    ClientRequest::CallToolRequest(CallToolRequest::new(CallToolRequestParams::new("tool")))
}

/// A timeout cancellation is queued for the service loop, which deals with it
/// after `await_response` has returned. The loop takes its queue in order, so
/// once it has sent a later notification it has dealt with the cancellation.
async fn flush_outbound_queue(client: &RunningService<RoleClient, ()>) {
    within(client.peer().notify_roots_list_changed())
        .await
        .expect("send a notification");
}

/// The events of one request, which must be the only request on the wire.
fn single_request(wire: &[Wire]) -> RequestId {
    let Some(Wire::Request(id)) = wire.first() else {
        panic!("the request must come first: {wire:?}");
    };
    id.clone()
}

/// The response arrives at the instant the request times out, so the service
/// loop may hold the response and the caller's timeout cancellation at once,
/// and then takes them in either order. If it reads the response first, it
/// must not send the cancellation.
#[tokio::test(start_paused = true)]
async fn timeout_does_not_cancel_a_request_whose_response_was_read() {
    const TRIALS: usize = 200;

    for (timer, answer) in Timer::ALL
        .into_iter()
        .flat_map(|timer| [(timer, Answer::Result), (timer, Answer::Error)])
    {
        let (mut answered, mut timed_out, mut cancellations) = (0, 0, 0);
        for trial in 0..TRIALS {
            let (client, log) = client_of_answering_server(TIMEOUT, answer);
            let handle = client
                .peer()
                .send_request_with_option(tool_call(), timer.options())
                .await
                .expect("send request");
            let outcome = within(handle.await_response()).await;
            flush_outbound_queue(&client).await;
            within(client.cancel()).await.expect("stop the client");

            let wire = log.events();
            let id = single_request(&wire);
            let response = wire.iter().position(|e| *e == Wire::Response(id.clone()));
            let cancelled = wire.iter().position(|e| *e == Wire::Cancelled(id.clone()));
            cancellations += usize::from(cancelled.is_some());
            if let (Some(response), Some(cancelled)) = (response, cancelled) {
                assert!(
                    cancelled < response,
                    "{timer:?}, {answer:?}, trial {trial}: cancelled a request after reading \
                     its response: {wire:?}, caller got {outcome:?}"
                );
            }
            match (&outcome, answer) {
                (Err(ServiceError::Timeout { .. }), _) => {
                    timed_out += 1;
                    assert!(
                        cancelled.is_some() || response.is_some(),
                        "{timer:?}, {answer:?}, trial {trial}: timed out with no response \
                         read, and did not cancel: {wire:?}"
                    );
                }
                (
                    Ok(ServerResult::CallToolResult(_)),
                    Answer::Result | Answer::ResultWithStringId,
                )
                | (Err(ServiceError::McpError(_)), Answer::Error) => {
                    answered += 1;
                    assert!(
                        cancelled.is_none(),
                        "{timer:?}, {answer:?}, trial {trial}: delivered the response of a \
                         cancelled request: {wire:?}"
                    );
                }
                _ => panic!(
                    "{timer:?}, {answer:?}, trial {trial}: unexpected outcome {outcome:?}, \
                     {wire:?}"
                ),
            }
        }
        println!(
            "{timer:?}, {answer:?}: answered {answered}, timed out {timed_out}, cancelled \
             {cancellations} of {TRIALS}"
        );
    }
}

/// A request whose response does not come in time is still cancelled.
#[tokio::test(start_paused = true)]
async fn timeout_cancels_a_request_that_is_still_pending() {
    for timer in Timer::ALL {
        let (client, log) = client_of_answering_server(TIMEOUT * 10, Answer::Result);
        let handle = client
            .peer()
            .send_request_with_option(tool_call(), timer.options())
            .await
            .expect("send request");
        let outcome = within(handle.await_response()).await;
        flush_outbound_queue(&client).await;
        within(client.cancel()).await.expect("stop the client");

        assert!(
            matches!(outcome, Err(ServiceError::Timeout { .. })),
            "{timer:?}: {outcome:?}"
        );
        let wire = log.events();
        let id = single_request(&wire);
        assert_eq!(
            wire,
            [Wire::Request(id.clone()), Wire::Cancelled(id)],
            "{timer:?}"
        );
    }
}

/// Cancelling a handle after the service loop has read the response sends
/// nothing, also when the response carries the numeric id as a string.
#[tokio::test]
async fn cancel_after_the_response_was_read_sends_nothing() {
    for answer in [Answer::Result, Answer::Error, Answer::ResultWithStringId] {
        let (client, log) = client_of_answering_server(Duration::ZERO, answer);
        let handle = client
            .peer()
            .send_request_with_option(tool_call(), PeerRequestOptions::no_options())
            .await
            .expect("send request");
        // The loop routes a response in the same turn in which it reads it, so
        // once this task runs again the request is no longer pending.
        within(log.response_read.notified()).await;
        within(handle.cancel(Some("no longer needed".to_owned())))
            .await
            .expect("cancel");
        within(client.cancel()).await.expect("stop the client");

        let wire = log.events();
        let id = single_request(&wire);
        assert_eq!(
            wire,
            [
                Wire::Request(id.clone()),
                Wire::Response(answer.response_id(id))
            ],
            "{answer:?}"
        );
    }
}
