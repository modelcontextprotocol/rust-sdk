#![cfg(all(
    feature = "transport-streamable-http-client",
    feature = "transport-streamable-http-client-reqwest",
    feature = "transport-streamable-http-server",
    not(feature = "local")
))]
//! `ObservedHttpClient` reports what goes over the wire, and otherwise behaves as the
//! `reqwest::Client` it sends with.
//!
//! A raw TCP server sends each response byte for byte, so that it can break one off or leave it
//! open.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::StreamExt;
use http::{HeaderMap, HeaderName, HeaderValue};
use rmcp::{
    ServiceExt,
    model::{
        ClientConfig, ClientJsonRpcMessage, ClientNotification, ClientRequest,
        InitializedNotification, PingRequest, RequestId,
    },
    transport::{
        HttpExchangeEvent, HttpExchangeId, HttpExchangeOutcome, ObservedHttpClient,
        StreamableHttpClientTransport,
        streamable_http_client::{
            StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
            StreamableHttpPostResponse, StreamableHttpResponseLimits,
        },
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
};

mod common;
use common::calculator::Calculator;

/// Generous; every exchange here is over in well under a second.
const DEADLINE: Duration = Duration::from_secs(10);

const PING: &str = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
const RESULT: &str = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;

/// The events of an observer in owned form.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<(HttpExchangeId, Seen)>>>);

#[derive(Clone, Debug)]
enum Seen {
    Request {
        line: String,
        headers: HeaderMap,
        body: String,
    },
    Response {
        status: u16,
        headers: HeaderMap,
    },
    Body(String),
    End(&'static str),
}

impl Log {
    fn observer(&self) -> impl Fn(HttpExchangeId, HttpExchangeEvent<'_>) + Send + Sync + 'static {
        let log = self.0.clone();
        move |id, event| {
            let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
            let seen = match event {
                HttpExchangeEvent::Request {
                    method,
                    url,
                    headers,
                    body,
                    ..
                } => Seen::Request {
                    line: format!("{method} {url}"),
                    headers: headers.clone(),
                    body: text(body),
                },
                HttpExchangeEvent::Response {
                    status, headers, ..
                } => Seen::Response {
                    status: status.as_u16(),
                    headers: headers.clone(),
                },
                HttpExchangeEvent::Body { chunk, .. } => Seen::Body(text(chunk)),
                HttpExchangeEvent::End { outcome, .. } => Seen::End(match outcome {
                    HttpExchangeOutcome::Complete => "complete",
                    HttpExchangeOutcome::Closed => "closed",
                    HttpExchangeOutcome::Failed(_) => "failed",
                    _ => "unknown",
                }),
                _ => return,
            };
            log.lock().unwrap().push((id, seen));
        }
    }

    fn client(&self) -> ObservedHttpClient {
        ObservedHttpClient::new(self.observer())
    }

    fn events(&self) -> Vec<Seen> {
        let log = self.0.lock().unwrap();
        log.iter().map(|(_, seen)| seen.clone()).collect()
    }

    /// The exchanges in the order they started, each as `[method, status, body, end]`. Chunks that
    /// follow one another are joined, since where the connection cuts them is up to the system.
    fn exchanges(&self) -> Vec<Vec<String>> {
        let mut exchanges: Vec<(HttpExchangeId, Vec<String>, bool)> = Vec::new();
        for (id, seen) in self.0.lock().unwrap().iter() {
            if !exchanges.iter().any(|(known, ..)| known == id) {
                exchanges.push((*id, Vec::new(), false));
            }
            let (_, outline, in_body) = exchanges
                .iter_mut()
                .find(|(known, ..)| known == id)
                .unwrap();
            let entry = match seen {
                Seen::Request { line, .. } => line.split(' ').next().unwrap().to_owned(),
                Seen::Response { status, .. } => status.to_string(),
                Seen::Body(chunk) if *in_body => {
                    outline.last_mut().unwrap().push_str(chunk);
                    continue;
                }
                Seen::Body(chunk) => chunk.clone(),
                Seen::End(outcome) => (*outcome).to_owned(),
            };
            *in_body = matches!(seen, Seen::Body(_));
            outline.push(entry);
        }
        exchanges
            .into_iter()
            .map(|(_, outline, _)| outline)
            .collect()
    }
}

#[derive(Clone)]
struct Reply {
    bytes: String,
    /// Keep the connection open instead of closing it after the bytes.
    hold: bool,
}

impl Reply {
    /// Exactly these bytes.
    fn raw(bytes: impl Into<String>) -> Self {
        Self {
            bytes: bytes.into(),
            hold: false,
        }
    }

    /// A whole response with a `Content-Length`. `head` is the status and any headers.
    fn new(head: &str, body: &str) -> Self {
        let length = body.len();
        Self::raw(format!(
            "HTTP/1.1 {head}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
        ))
    }

    fn json(body: &str) -> Self {
        Self::new("200 OK\r\ncontent-type: application/json", body)
    }

    /// A chunked event stream with these chunks, but not its end, which `finished` adds.
    fn sse(chunks: &[&str]) -> Self {
        let mut bytes = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                         transfer-encoding: chunked\r\nconnection: close\r\n\r\n"
            .to_owned();
        for chunk in chunks {
            bytes.push_str(&format!("{:x}\r\n{chunk}\r\n", chunk.len()));
        }
        Self::raw(bytes)
    }

    fn finished(mut self) -> Self {
        self.bytes.push_str("0\r\n\r\n");
        self
    }

    fn held(mut self) -> Self {
        self.hold = true;
        self
    }
}

struct RawServer {
    uri: Arc<str>,
    /// The requests as they arrived.
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl Drop for RawServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Answers one request per connection with these replies in turn, over and over.
async fn serve(replies: impl Into<Vec<Reply>>) -> RawServer {
    let replies = replies.into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = Arc::from(format!("http://{}/mcp", listener.local_addr().unwrap()));
    let requests = Arc::default();
    let received = Arc::clone(&requests);
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        for reply in replies.iter().cycle() {
            let (stream, _) = listener.accept().await.unwrap();
            connections.spawn(respond(stream, reply.clone(), Arc::clone(&received)));
        }
    });
    RawServer {
        uri,
        requests,
        task,
    }
}

async fn respond(mut stream: TcpStream, reply: Reply, received: Arc<Mutex<Vec<String>>>) {
    let mut request = Vec::new();
    while !is_whole(&request) {
        match stream.read_buf(&mut request).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
    received
        .lock()
        .unwrap()
        .push(String::from_utf8(request).unwrap());
    // The client may close the connection before it has read all of this.
    let _ = stream.write_all(reply.bytes.as_bytes()).await;
    if reply.hold {
        std::future::pending::<()>().await;
    }
    let _ = stream.shutdown().await;
}

fn is_whole(request: &[u8]) -> bool {
    let request = String::from_utf8_lossy(request);
    let Some((head, body)) = request.split_once("\r\n\r\n") else {
        return false;
    };
    let length = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
        .unwrap_or(0);
    body.len() >= length
}

fn ping() -> ClientJsonRpcMessage {
    ClientJsonRpcMessage::request(
        ClientRequest::PingRequest(PingRequest::default()),
        RequestId::Number(1),
    )
}

fn initialized() -> ClientJsonRpcMessage {
    ClientJsonRpcMessage::notification(ClientNotification::InitializedNotification(
        InitializedNotification::default(),
    ))
}

type PostResult = Result<StreamableHttpPostResponse, StreamableHttpError<reqwest::Error>>;

async fn post<C>(client: &C, uri: &Arc<str>, message: ClientJsonRpcMessage) -> PostResult
where
    C: StreamableHttpClient<Error = reqwest::Error>,
{
    let session = Some(Arc::from("session-1"));
    let post = client.post_message(uri.clone(), message, session, None, HashMap::new());
    tokio::time::timeout(DEADLINE, post)
        .await
        .expect("the POST must finish")
}

/// Everything a caller can tell about a result, down to the events of a stream.
async fn describe(result: PostResult) -> String {
    match result {
        Ok(StreamableHttpPostResponse::Sse(stream, session)) => {
            let events = tokio::time::timeout(DEADLINE, stream.collect::<Vec<_>>())
                .await
                .expect("the stream must end");
            format!("{session:?} {events:?}")
        }
        Err(error) => format!("{error} {error:?}"),
        other => format!("{other:?}"),
    }
}

#[tokio::test]
async fn an_exchange_is_reported_as_it_went_over_the_wire() {
    // `CallToolResult` has no place for `notModeled`, so a typed result loses it.
    let body =
        r#"{ "jsonrpc": "2.0", "id": 1, "result": { "content": [], "notModeled": "kept" } }"#;
    let server = serve([Reply::new(
        "200 OK\r\ncontent-type: application/json\r\nx-request-id: abc",
        body,
    )])
    .await;
    let log = Log::default();
    let custom = (
        HeaderName::from_static("x-custom"),
        HeaderValue::from_static("custom"),
    );
    log.client()
        .post_message(
            server.uri.clone(),
            ping(),
            Some(Arc::from("session-1")),
            Some("token-1".to_owned()),
            HashMap::from([custom]),
        )
        .await
        .unwrap();

    assert_eq!(log.exchanges(), [["POST", "200", body, "complete"]]);
    let events = log.events();
    let Seen::Request {
        line,
        headers,
        body,
    } = &events[0]
    else {
        panic!("expected the request first, got {events:?}");
    };
    assert_eq!(*line, format!("POST {}", server.uri));
    assert_eq!(body, PING);
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["mcp-session-id"], "session-1");
    assert_eq!(headers["authorization"], "Bearer token-1");
    assert_eq!(headers["x-custom"], "custom");
    let Seen::Response { headers, .. } = &events[1] else {
        panic!("expected the response second, got {events:?}");
    };
    assert_eq!(headers["x-request-id"], "abc");

    let requests = server.requests.lock().unwrap();
    let Seen::Request { headers, .. } = &events[0] else {
        unreachable!()
    };
    assert!(requests[0].starts_with("POST /mcp HTTP/1.1\r\n"));
    for (name, value) in headers {
        let line = format!("\r\n{name}: {}\r\n", value.to_str().unwrap());
        assert!(requests[0].contains(&line), "{line:?} not in {requests:?}");
    }
    assert!(requests[0].ends_with(PING), "{requests:?}");
}

#[tokio::test]
async fn headers_the_client_adds_on_its_own_are_not_reported() {
    let server = serve([Reply::json(RESULT)]).await;
    let mut defaults = HeaderMap::new();
    defaults.insert("x-default", HeaderValue::from_static("default"));
    let client = reqwest::Client::builder()
        .default_headers(defaults)
        .build()
        .unwrap();
    let log = Log::default();
    let client = ObservedHttpClient::with_client(client, log.observer());
    post(&client, &server.uri, ping()).await.unwrap();

    let sent = server.requests.lock().unwrap()[0].clone();
    assert!(sent.contains("x-default: default"), "{sent}");
    let events = log.events();
    assert!(
        matches!(&events[0], Seen::Request { headers, .. } if !headers.contains_key("x-default")),
        "{events:?}"
    );
}

#[rstest::rstest]
#[case::stream(
    Reply::sse(&["data: a\n\n", "data: b\n\n"]).finished(),
    &["200", "data: a\n\ndata: b\n\n", "complete"]
)]
#[case::error(Reply::new("400 Bad Request", "why"), &["400", "why", "complete"])]
#[case::rate_limit(Reply::new("429 Too Many Requests", "why"), &["429", "closed"])]
#[case::wrong_content_type(
    Reply::new("200 OK\r\ncontent-type: text/html", "why"),
    &["200", "closed"]
)]
#[tokio::test]
async fn a_body_is_reported_as_far_as_it_is_read(#[case] reply: Reply, #[case] seen: &[&str]) {
    let server = serve([reply]).await;
    let log = Log::default();
    describe(post(&log.client(), &server.uri, ping()).await).await;
    let exchanges = log.exchanges();
    assert_eq!(exchanges.len(), 1, "{exchanges:?}");
    assert_eq!(exchanges[0][1..], *seen);
}

#[tokio::test]
async fn an_observer_that_panics_changes_nothing() {
    let server = serve([Reply::sse(&["data: a\n\n"]).finished()]).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let client = ObservedHttpClient::new(move |_, _| {
        counter.fetch_add(1, Ordering::Relaxed);
        panic!("a bug in the observer");
    });
    let plain = describe(post(&reqwest::Client::new(), &server.uri, ping()).await).await;
    let observed = describe(post(&client, &server.uri, ping()).await).await;
    assert_eq!(observed, plain);
    // The request, the response, its body and the end.
    assert!(calls.load(Ordering::Relaxed) >= 4);
}

#[tokio::test]
async fn limits_apply_as_for_a_plain_client() {
    async fn results<C>(client: C, uri: &Arc<str>) -> [String; 3]
    where
        C: StreamableHttpClient<Error = reqwest::Error>,
    {
        let none = HashMap::new;
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_json_response_size = 8;
        let json = client
            .post_message_with_response_limits(uri.clone(), ping(), None, None, none(), limits)
            .await;
        let posted = client
            .post_message_with_max_sse_event_size(uri.clone(), ping(), None, None, none(), 8)
            .await;
        let stream = client
            .get_stream_with_max_sse_event_size(uri.clone(), None, None, None, none(), 8)
            .await
            .unwrap();
        let got = format!("{:?}", stream.collect::<Vec<_>>().await);
        [describe(json).await, describe(posted).await, got]
    }

    let long = Reply::sse(&["data: longer than the limit\n\n"]).finished();
    let server = serve([Reply::json(RESULT), long.clone(), long]).await;
    let plain = results(reqwest::Client::new(), &server.uri).await;
    for result in &plain {
        assert!(result.contains("TooLarge"), "{result}");
    }
    assert_eq!(results(Log::default().client(), &server.uri).await, plain);
}

#[tokio::test]
async fn a_token_is_not_printed_by_debug() {
    let server = serve([Reply::json(RESULT)]).await;
    let printed = Arc::new(Mutex::new(String::new()));
    let output = printed.clone();
    let client = ObservedHttpClient::new(move |_, event| {
        output.lock().unwrap().push_str(&format!("{event:?}\n"));
    });
    client
        .post_message(
            server.uri.clone(),
            ping(),
            None,
            Some("token-1".to_owned()),
            HashMap::new(),
        )
        .await
        .unwrap();

    let printed = printed.lock().unwrap();
    assert!(printed.contains("authorization"), "{printed}");
    assert!(!printed.contains("token-1"), "{printed}");
    assert!(
        printed.contains(&PING.escape_debug().to_string()),
        "{printed}"
    );
}

#[tokio::test]
async fn a_stream_is_reported_as_it_arrives() {
    let event = "data: first\n\n";
    let server = serve([Reply::sse(&[event]).held()]).await;
    let log = Log::default();
    let Ok(StreamableHttpPostResponse::Sse(mut stream, _)) =
        post(&log.client(), &server.uri, ping()).await
    else {
        panic!("expected a stream");
    };
    let first = tokio::time::timeout(DEADLINE, stream.next())
        .await
        .expect("an event must not wait for the stream to end");
    assert_eq!(first.unwrap().unwrap().data.as_deref(), Some("first"));
    assert_eq!(log.exchanges(), [["POST", "200", event]]);

    drop(stream);
    assert_eq!(log.exchanges(), [["POST", "200", event, "closed"]]);
}

#[tokio::test]
async fn overlapping_exchanges_have_their_own_ids() {
    let event = "data: first\n\n";
    let server = serve([
        Reply::sse(&[event]).held(),
        Reply::json(RESULT),
        Reply::new("400 Bad Request", ""),
    ])
    .await;
    let log = Log::default();
    let client = log.client();
    let stream = client
        .get_stream(server.uri.clone(), None, None, None, HashMap::new())
        .await
        .unwrap();
    // A clone, as the transport makes for each of its tasks.
    post(&client.clone(), &server.uri, ping()).await.unwrap();
    drop(stream);
    // Another client with the same observer.
    post(&log.client(), &server.uri, ping()).await.unwrap_err();

    let exchanges = log.exchanges();
    assert_eq!(exchanges.len(), 3, "{exchanges:?}");
    assert_eq!(exchanges[0][..2], ["GET", "200"]);
    assert_eq!(exchanges[0].last().unwrap(), "closed");
    assert_eq!(exchanges[1], ["POST", "200", RESULT, "complete"]);
    assert_eq!(exchanges[2], ["POST", "400", "complete"]);
}

#[tokio::test]
async fn an_exchange_that_fails_says_so() {
    // Closed without an answer.
    let server = serve([Reply::raw("")]).await;
    let log = Log::default();
    post(&log.client(), &server.uri, ping()).await.unwrap_err();
    assert_eq!(log.exchanges(), [["POST", "failed"]]);

    let broken_off = Reply::raw(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 99\r\n\r\n{\"json",
    );
    let server = serve([broken_off]).await;
    let log = Log::default();
    post(&log.client(), &server.uri, ping()).await.unwrap_err();
    assert_eq!(log.exchanges(), [["POST", "200", "{\"json", "failed"]]);
}

#[tokio::test]
async fn an_exchange_the_transport_lets_go_of_is_closed() {
    // A challenge is answered from its header, whatever the body.
    let challenge = "HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Bearer realm=\"test\"\r\n\
                     content-length: 99\r\n\r\n";
    let server = serve([Reply::raw(challenge).held()]).await;
    let log = Log::default();
    post(&log.client(), &server.uri, ping()).await.unwrap_err();
    assert_eq!(log.exchanges(), [["POST", "401", "closed"]]);

    let server = serve([Reply::raw("").held()]).await;
    let log = Log::default();
    let client = log.client();
    let unanswered = post(&client, &server.uri, ping());
    tokio::time::timeout(Duration::from_millis(100), unanswered)
        .await
        .unwrap_err();
    assert_eq!(log.exchanges(), [["POST", "closed"]]);
}

#[tokio::test]
async fn an_empty_body_is_complete() {
    let server = serve([Reply::new("202 Accepted", "")]).await;
    let log = Log::default();
    post(&log.client(), &server.uri, initialized())
        .await
        .unwrap();
    assert_eq!(log.exchanges(), [["POST", "202", "complete"]]);
}

#[tokio::test]
async fn a_redirect_that_was_followed_is_part_of_its_exchange() {
    let redirect = Reply::new("307 Temporary Redirect\r\nlocation: /moved", "");
    let server = serve([redirect, Reply::json(RESULT)]).await;
    let log = Log::default();
    post(&log.client(), &server.uri, ping()).await.unwrap();
    assert_eq!(log.exchanges(), [["POST", "200", RESULT, "complete"]]);
}

#[tokio::test]
async fn a_redirect_to_another_origin_is_not_followed() {
    let other = serve([Reply::json(RESULT)]).await;
    let head = format!("307 Temporary Redirect\r\nlocation: {}", other.uri);
    let server = serve([Reply::new(&head, "")]).await;
    let log = Log::default();
    post(&log.client(), &server.uri, ping()).await.unwrap_err();
    assert_eq!(log.exchanges(), [["POST", "307", "complete"]]);
}

#[rstest::rstest]
#[case::accepted(initialized(), Reply::new("202 Accepted", ""))]
#[case::no_content(initialized(), Reply::new("204 No Content", ""))]
#[case::empty_ok(initialized(), Reply::new("200 OK", ""))]
#[case::empty_ok_to_a_request(ping(), Reply::new("200 OK", ""))]
#[case::json(ping(), Reply::json(RESULT))]
#[case::json_with_session(
    ping(),
    Reply::new(
        "200 OK\r\ncontent-type: application/json\r\nmcp-session-id: s",
        RESULT
    )
)]
#[case::invalid_json(ping(), Reply::json("not json"))]
#[case::json_broken_off(
    ping(),
    Reply::raw("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 99\r\n\r\n{")
)]
#[case::json_declared_too_large(
    ping(),
    Reply::raw(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 99999999\r\n\r\n{"
    )
    .held()
)]
#[case::stream(ping(), Reply::sse(&["id: 1\ndata: a\n\n", "data: b\n\n"]).finished())]
#[case::stream_broken_off(ping(), Reply::sse(&["data: a\n\n"]))]
#[case::wrong_content_type(ping(), Reply::new("200 OK\r\ncontent-type: text/html", "<p>"))]
#[case::challenge(
    ping(),
    Reply::new("401 Unauthorized\r\nwww-authenticate: Bearer realm=\"test\"", "no")
)]
#[case::missing_scope(
    ping(),
    Reply::new(
        "403 Forbidden\r\nwww-authenticate: Bearer error=\"insufficient_scope\", scope=\"a\"",
        "no"
    )
)]
#[case::session_gone(ping(), Reply::new("404 Not Found", "gone"))]
#[case::rate_limit(ping(), Reply::new("429 Too Many Requests\r\nretry-after: 17", "slow"))]
#[case::json_rpc_error(
    ping(),
    Reply::new(
        "503 Service Unavailable\r\ncontent-type: application/json",
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"down"}}"#
    )
)]
#[case::not_http(ping(), Reply::raw("hello\r\n\r\n"))]
#[tokio::test]
async fn a_post_has_the_result_of_a_plain_client(
    #[case] message: ClientJsonRpcMessage,
    #[case] reply: Reply,
) {
    let server = serve([reply]).await;
    let plain = post(&reqwest::Client::new(), &server.uri, message.clone()).await;
    let observed = post(&Log::default().client(), &server.uri, message).await;
    assert_eq!(describe(observed).await, describe(plain).await);
}

#[rstest::rstest]
#[case::stream(
    Reply::sse(&["data: a\n\n"]).finished(),
    &["200", "data: a\n\n", "complete"],
    &["200", "closed"]
)]
#[case::unsupported(
    Reply::new("405 Method Not Allowed", ""),
    &["405", "complete"],
    &["405", "complete"]
)]
#[case::session_gone(Reply::new("404 Not Found", "gone"), &["404", "closed"], &["404", "closed"])]
#[case::unavailable(
    Reply::new("503 Service Unavailable\r\nretry-after: 17", "down"),
    &["503", "closed"],
    &["503", "closed"]
)]
#[case::wrong_content_type(
    Reply::new("200 OK\r\ncontent-type: text/html", "<p>"),
    &["200", "closed"],
    &["200", "closed"]
)]
#[tokio::test]
async fn a_get_and_a_delete_have_the_results_of_a_plain_client(
    #[case] reply: Reply,
    #[case] got: &[&str],
    #[case] deleted: &[&str],
) {
    async fn results<C>(client: C, uri: &Arc<str>) -> [String; 2]
    where
        C: StreamableHttpClient<Error = reqwest::Error>,
    {
        let session: Arc<str> = Arc::from("session-1");
        let stream = client
            .get_stream(
                uri.clone(),
                Some(session.clone()),
                Some("event-1".to_owned()),
                None,
                HashMap::new(),
            )
            .await;
        let stream = match stream {
            Ok(stream) => format!("{:?}", stream.collect::<Vec<_>>().await),
            Err(error) => format!("{error} {error:?}"),
        };
        let deleted = client
            .delete_session(uri.clone(), session, None, HashMap::new())
            .await;
        [stream, format!("{deleted:?}")]
    }

    let server = serve([reply]).await;
    let log = Log::default();
    let plain = results(reqwest::Client::new(), &server.uri).await;
    assert_eq!(results(log.client(), &server.uri).await, plain);
    let expected = [[&["GET"], got].concat(), [&["DELETE"], deleted].concat()];
    assert_eq!(log.exchanges(), expected);
}

#[tokio::test]
async fn a_client_session_is_reported_through_the_transport() -> anyhow::Result<()> {
    let config = StreamableHttpServerConfig::default();
    let shutdown = config.cancellation_token.clone();
    let service: StreamableHttpService<Calculator, LocalSessionManager> =
        StreamableHttpService::new(|| Ok(Calculator::new()), Default::default(), config);
    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let uri = format!("http://{}/mcp", listener.local_addr()?);
    let server = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { shutdown.cancelled_owned().await })
                .await
        }
    });

    let log = Log::default();
    let transport = StreamableHttpClientTransport::with_client(
        log.client(),
        StreamableHttpClientTransportConfig::with_uri(uri),
    );
    let client = ClientConfig::default().serve(transport).await?;
    client.list_tools(None).await?;
    client.cancel().await?;
    shutdown.cancel();
    server.await??;

    let listed = log
        .events()
        .iter()
        .any(|seen| matches!(seen, Seen::Request { body, .. } if body.contains("tools/list")));
    assert!(listed, "{:?}", log.exchanges());
    for exchange in log.exchanges() {
        let ends = ["complete", "closed"];
        assert!(
            ends.contains(&exchange.last().unwrap().as_str()),
            "{exchange:?}"
        );
    }
    Ok(())
}
