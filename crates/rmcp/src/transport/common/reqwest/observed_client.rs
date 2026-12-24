use std::{
    collections::HashMap,
    error::Error,
    fmt,
    ops::Deref,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Poll, ready},
};

use bytes::Bytes;
use futures::{
    Stream, StreamExt,
    stream::{self, BoxStream},
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use sse_stream::Sse;

use super::streamable_http_client::HttpSender;
use crate::{
    model::ClientJsonRpcMessage,
    transport::{common::client_side_sse::DEFAULT_MAX_SSE_EVENT_SIZE, streamable_http_client::*},
};

/// Identifies one HTTP exchange of an [`ObservedHttpClient`]: a request and its response.
///
/// Ids are unique within the process. Exchanges overlap, so an observer that puts the events of one
/// together keys them by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HttpExchangeId(usize);

static NEXT_EXCHANGE_ID: AtomicUsize = AtomicUsize::new(0);

impl fmt::Display for HttpExchangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// What an [`ObservedHttpClient`] reports about an exchange.
///
/// An exchange is one [`Request`](Self::Request), then at most one [`Response`](Self::Response)
/// with any number of [`Body`](Self::Body) chunks, then exactly one [`End`](Self::End).
///
/// URLs, headers and bodies are passed as they are, credentials included, and the error of a
/// [failed](HttpExchangeOutcome::Failed) exchange can name the URL. The value of an `Authorization`
/// header that the transport set from a token is marked [sensitive](HeaderValue::is_sensitive), so
/// `Debug` doesn't print it. It does print the rest, such as `Mcp-Session-Id`.
#[derive(Debug)]
#[non_exhaustive]
pub enum HttpExchangeEvent<'a> {
    /// The request is about to be sent.
    #[non_exhaustive]
    Request {
        method: &'a Method,
        url: &'a str,
        /// The headers the transport set. Those that `reqwest` or the connection add on their
        /// own, such as the client's default headers, `User-Agent` and `Host`, aren't among them.
        headers: &'a HeaderMap,
        /// Empty when the request has no body.
        body: &'a Bytes,
    },
    /// The status and headers of the response have arrived. When the client followed a redirect,
    /// this is the last response, not the redirect. When `reqwest` decodes the body, it has already
    /// removed `Content-Encoding` and `Content-Length`.
    #[non_exhaustive]
    Response {
        status: StatusCode,
        headers: &'a HeaderMap,
    },
    /// The next part of the response body, after `reqwest` has undone any content encoding.
    ///
    /// Chunks are cut wherever the connection cut them. One can hold part of a JSON message or of
    /// an SSE event, or several. Nothing is held back to report them: a stream that stays open
    /// reports each as the transport reads it.
    #[non_exhaustive]
    Body { chunk: &'a Bytes },
    /// Nothing more of this exchange follows.
    #[non_exhaustive]
    End { outcome: HttpExchangeOutcome<'a> },
}

/// How an HTTP exchange ended.
#[derive(Debug)]
#[non_exhaustive]
pub enum HttpExchangeOutcome<'a> {
    /// The response was read to its end.
    Complete,
    /// The transport let go of the exchange first: it cancelled the request, had no use for the
    /// body, reached a size limit, or closed a stream.
    Closed,
    /// The request couldn't be sent, or its response couldn't be read.
    Failed(&'a (dyn Error + Send + Sync + 'static)),
}

type Observer = dyn Fn(HttpExchangeId, HttpExchangeEvent<'_>) + Send + Sync;

/// A [`StreamableHttpClient`] that reports the HTTP side of its exchanges, for logging, tracing or
/// showing what went over the wire.
///
/// The transport interprets each response and keeps only what the protocol needs, so its status,
/// headers and body, and any field that the typed results don't model, are otherwise lost. This
/// sends and interprets exactly as a [`reqwest::Client`] does, and calls the observer along the
/// way.
///
/// The body is reported as the transport reads it, and it doesn't read one that can't change the
/// result, such as that of an auth challenge, a 429, a 5xx that isn't JSON, or a response with an
/// unexpected content type. Such an exchange ends as [`Closed`](HttpExchangeOutcome::Closed).
///
/// The observer only looks: nothing it does changes the exchange, and a panic in it is caught and
/// logged. It runs inside the transport's task, so it should return quickly. For anything slow, hand
/// the event to a channel without waiting for room in it. See [`HttpExchangeEvent`] for what to keep
/// out of logs.
///
/// OAuth requests aren't reported. An `AuthClient` can wrap this client, and the MCP requests it then
/// sends are.
///
/// # Example
///
/// ```rust,no_run
/// use rmcp::transport::{
///     HttpExchangeEvent, ObservedHttpClient, StreamableHttpClientTransport,
///     streamable_http_client::StreamableHttpClientTransportConfig,
/// };
///
/// let client = ObservedHttpClient::new(|id, event| match event {
///     HttpExchangeEvent::Request { method, url, .. } => println!("{id} > {method} {url}"),
///     HttpExchangeEvent::Response { status, headers, .. } => println!("{id} < {status} {headers:?}"),
///     HttpExchangeEvent::Body { chunk, .. } => println!("{id} < {}", String::from_utf8_lossy(chunk)),
///     HttpExchangeEvent::End { outcome, .. } => println!("{id} {outcome:?}"),
///     _ => {}
/// });
/// let transport = StreamableHttpClientTransport::with_client(
///     client,
///     StreamableHttpClientTransportConfig::with_uri("http://localhost:8000/mcp"),
/// );
/// ```
#[derive(Clone)]
pub struct ObservedHttpClient {
    client: reqwest::Client,
    observer: Arc<Observer>,
}

impl fmt::Debug for ObservedHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObservedHttpClient")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl ObservedHttpClient {
    /// Observe the exchanges of the client that [`StreamableHttpClientTransport::from_uri`] uses,
    /// including its redirect handling.
    pub fn new(
        observer: impl Fn(HttpExchangeId, HttpExchangeEvent<'_>) + Send + Sync + 'static,
    ) -> Self {
        Self::with_client(
            StreamableHttpClientTransport::default_http_client(),
            observer,
        )
    }

    /// Observe the exchanges of your own `reqwest::Client`.
    pub fn with_client(
        client: reqwest::Client,
        observer: impl Fn(HttpExchangeId, HttpExchangeEvent<'_>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            client,
            observer: Arc::new(observer),
        }
    }

    fn sender(&self) -> HttpSender<'_> {
        HttpSender {
            client: &self.client,
            observed: Some(self),
        }
    }

    /// Send a request and report it, its response, and the body as the caller reads it.
    pub(super) async fn send(
        &self,
        request: reqwest::Request,
    ) -> Result<HttpResponse, reqwest::Error> {
        let mut exchange = Exchange {
            id: HttpExchangeId(NEXT_EXCHANGE_ID.fetch_add(1, Ordering::Relaxed)),
            observer: self.observer.clone(),
            ended: false,
        };
        let body = request
            .body()
            .and_then(|body| body.as_bytes())
            .map(Bytes::copy_from_slice)
            .unwrap_or_default();
        exchange.report(HttpExchangeEvent::Request {
            method: request.method(),
            url: request.url().as_str(),
            headers: request.headers(),
            body: &body,
        });
        match self.client.execute(request).await {
            Ok(response) => {
                exchange.report(HttpExchangeEvent::Response {
                    status: response.status(),
                    headers: response.headers(),
                });
                // The transport doesn't read a body that it knows to be empty.
                if response.content_length() == Some(0) {
                    exchange.end(HttpExchangeOutcome::Complete);
                }
                Ok(HttpResponse {
                    response,
                    exchange: Some(exchange),
                })
            }
            Err(error) => {
                exchange.end(HttpExchangeOutcome::Failed(&error));
                Err(error)
            }
        }
    }
}

impl StreamableHttpClient for ObservedHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_token,
            custom_headers,
            StreamableHttpResponseLimits::default(),
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_token,
            custom_headers,
            StreamableHttpResponseLimits {
                max_sse_event_size,
                ..Default::default()
            },
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.sender()
            .post_message(uri, message, session_id, auth_token, custom_headers, limits)
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.sender()
            .delete_session(uri, session_id, auth_token, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_token,
            custom_headers,
            DEFAULT_MAX_SSE_EVENT_SIZE,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        self.sender()
            .get_stream(
                uri,
                session_id,
                last_event_id,
                auth_token,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}

/// An exchange under way. Dropping it ends it, so a request that is cancelled and a stream that is
/// closed are reported too.
struct Exchange {
    id: HttpExchangeId,
    observer: Arc<Observer>,
    ended: bool,
}

impl Exchange {
    fn report(&self, event: HttpExchangeEvent<'_>) {
        // A panic would take the transport's task down with it, and from `Drop` the process.
        let report = AssertUnwindSafe(|| (self.observer)(self.id, event));
        if catch_unwind(report).is_err() {
            tracing::error!("the observer of HTTP exchange {} panicked", self.id);
        }
    }

    fn end(&mut self, outcome: HttpExchangeOutcome<'_>) {
        if !std::mem::replace(&mut self.ended, true) {
            self.report(HttpExchangeEvent::End { outcome });
        }
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.end(HttpExchangeOutcome::Closed);
    }
}

/// A response that keeps its exchange, if that is observed, for as long as it is in use.
///
/// Whatever consumes a [`reqwest::Response`] has to be added here, so its body can't be read behind
/// the observer's back.
pub(super) struct HttpResponse {
    response: reqwest::Response,
    exchange: Option<Exchange>,
}

impl HttpResponse {
    pub(super) fn unobserved(response: reqwest::Response) -> Self {
        Self {
            response,
            exchange: None,
        }
    }

    pub(super) fn error_for_status(self) -> Result<Self, reqwest::Error> {
        Ok(Self {
            response: self.response.error_for_status()?,
            exchange: self.exchange,
        })
    }

    pub(super) fn bytes_stream(self) -> impl Stream<Item = Result<Bytes, reqwest::Error>> {
        let body = self.response.bytes_stream();
        let Some(mut exchange) = self.exchange else {
            return body.left_stream();
        };
        let mut body = body.boxed();
        stream::poll_fn(move |cx| {
            let next = ready!(body.poll_next_unpin(cx));
            match &next {
                Some(Ok(chunk)) => exchange.report(HttpExchangeEvent::Body { chunk }),
                Some(Err(error)) => exchange.end(HttpExchangeOutcome::Failed(error)),
                None => exchange.end(HttpExchangeOutcome::Complete),
            }
            Poll::Ready(next)
        })
        .right_stream()
    }
}

impl Deref for HttpResponse {
    type Target = reqwest::Response;

    fn deref(&self) -> &Self::Target {
        &self.response
    }
}
