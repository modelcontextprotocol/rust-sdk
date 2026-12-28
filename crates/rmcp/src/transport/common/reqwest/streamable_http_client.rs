use std::{borrow::Cow, collections::HashMap, sync::Arc};

use futures::stream::BoxStream;
use http::{
    HeaderMap, HeaderName, HeaderValue, StatusCode,
    header::{RETRY_AFTER, WWW_AUTHENTICATE},
};
use reqwest::header::ACCEPT;
use sse_stream::Sse;

use super::observed_client::{HttpResponse, ObservedHttpClient};
use crate::{
    model::{ClientJsonRpcMessage, JsonRpcMessage, ServerJsonRpcMessage},
    transport::{
        common::{
            client_side_http::{
                extract_scope_from_header, json_rpc_parse_error_message, legacy_discover_response,
                media_type_is, read_bounded_body, read_truncated_body, validate_custom_header,
            },
            client_side_sse::{DEFAULT_MAX_SSE_EVENT_SIZE, bounded_sse_stream},
            http_header::{
                EVENT_STREAM_MIME_TYPE, HEADER_LAST_EVENT_ID, HEADER_SESSION_ID, JSON_MIME_TYPE,
            },
        },
        streamable_http_client::*,
    },
};

impl From<reqwest::Error> for StreamableHttpError<reqwest::Error> {
    fn from(e: reqwest::Error) -> Self {
        StreamableHttpError::Client(e)
    }
}

const BODY_READ_FAILURE: &str = "<failed to read response body>";

fn truncated_read_failure(max_error_response_size: usize) -> String {
    BODY_READ_FAILURE[..BODY_READ_FAILURE.len().min(max_error_response_size)].to_owned()
}

async fn decode_error_body(
    body: Vec<u8>,
    content_type: Option<HeaderValue>,
    max_error_response_size: usize,
) -> String {
    if body.is_empty() {
        return String::new();
    }
    // Decode only the bounded, in-memory body, using reqwest's
    // feature-dependent charset and BOM handling. No network
    // stream or Content-Encoding is carried into this response.
    let mut buffered = http::Response::new(body);
    if let Some(content_type) = content_type {
        buffered
            .headers_mut()
            .insert(reqwest::header::CONTENT_TYPE, content_type);
    }
    reqwest::Response::from(buffered)
        .text()
        .await
        .unwrap_or_else(|_| truncated_read_failure(max_error_response_size))
}

/// Applies custom headers to a request builder, rejecting reserved headers.
fn apply_custom_headers(
    mut builder: reqwest::RequestBuilder,
    custom_headers: HashMap<HeaderName, HeaderValue>,
) -> Result<reqwest::RequestBuilder, StreamableHttpError<reqwest::Error>> {
    for (name, value) in custom_headers {
        validate_custom_header(&name).map_err(StreamableHttpError::ReservedHeaderConflict)?;
        builder = builder.header(name, value);
    }
    Ok(builder)
}

/// Attempts to parse `body` as a JSON-RPC error message.
/// Returns `None` if the body is not parseable or is not a `JsonRpcMessage::Error`.
fn parse_json_rpc_error(body: &str) -> Option<ServerJsonRpcMessage> {
    match serde_json::from_str::<ServerJsonRpcMessage>(body) {
        Ok(message @ JsonRpcMessage::Error(_)) => Some(message),
        _ => None,
    }
}

// Retain only status and bounded Retry-After metadata for HTTP failures.
fn http_status_error(status: StatusCode, headers: &HeaderMap) -> Option<HttpStatusError> {
    if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
        return None;
    }
    let retry_after = headers
        .get(RETRY_AFTER)
        .filter(|value| value.as_bytes().len() <= MAX_RETRY_AFTER_BYTES)
        .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
        .map(str::to_owned);
    Some(HttpStatusError::new(status.as_u16(), retry_after))
}

/// Sends the requests of the reqwest-based clients and interprets their responses, reporting the
/// exchanges when an [`ObservedHttpClient`] asked for them.
pub(super) struct HttpSender<'a> {
    pub(super) client: &'a reqwest::Client,
    pub(super) observed: Option<&'a ObservedHttpClient>,
}

impl<'a> HttpSender<'a> {
    fn new(client: &'a reqwest::Client) -> Self {
        Self {
            client,
            observed: None,
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<HttpResponse, reqwest::Error> {
        match self.observed {
            Some(observed) => observed.send(request.build()?).await,
            None => Ok(HttpResponse::unobserved(request.send().await?)),
        }
    }

    pub(super) async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<reqwest::Error>>
    {
        let mut request_builder = self
            .client
            .get(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        let session_was_attached = session_id.is_some();
        if let Some(session_id) = session_id {
            request_builder = request_builder.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        if let Some(last_event_id) = last_event_id {
            request_builder = request_builder.header(HEADER_LAST_EVENT_ID, last_event_id);
        }
        if let Some(auth_header) = auth_token {
            request_builder = request_builder.bearer_auth(auth_header);
        }
        request_builder = apply_custom_headers(request_builder, custom_headers)?;
        let response = self.send(request_builder).await?;
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        if response.status() == reqwest::StatusCode::NOT_FOUND && session_was_attached {
            return Err(StreamableHttpError::SessionExpired);
        }
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            && let Some(header) = response.headers().get(WWW_AUTHENTICATE)
        {
            let header = header
                .to_str()
                .map_err(|_| {
                    StreamableHttpError::UnexpectedServerResponse(Cow::from(
                        "invalid www-authenticate header value",
                    ))
                })?
                .to_string();
            return Err(StreamableHttpError::AuthRequired(AuthRequiredError {
                www_authenticate_header: header,
            }));
        }
        if response.status() == reqwest::StatusCode::FORBIDDEN
            && let Some(header) = response.headers().get(WWW_AUTHENTICATE)
        {
            let header_str = header.to_str().map_err(|_| {
                StreamableHttpError::UnexpectedServerResponse(Cow::from(
                    "invalid www-authenticate header value",
                ))
            })?;
            let scope = extract_scope_from_header(header_str);
            return Err(StreamableHttpError::InsufficientScope(
                InsufficientScopeError {
                    www_authenticate_header: header_str.to_string(),
                    required_scope: scope,
                },
            ));
        }
        if let Some(error) = http_status_error(response.status(), response.headers()) {
            return Err(error.into());
        }
        let response = response.error_for_status()?;
        match response.headers().get(reqwest::header::CONTENT_TYPE) {
            Some(ct) => {
                if !media_type_is(ct.as_bytes(), EVENT_STREAM_MIME_TYPE)
                    && !media_type_is(ct.as_bytes(), JSON_MIME_TYPE)
                {
                    return Err(StreamableHttpError::UnexpectedContentType(Some(
                        String::from_utf8_lossy(ct.as_bytes()).to_string(),
                    )));
                }
            }
            None => {
                return Err(StreamableHttpError::UnexpectedContentType(None));
            }
        }
        let event_stream = bounded_sse_stream(response.bytes_stream(), max_sse_event_size);
        Ok(event_stream)
    }

    pub(super) async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<reqwest::Error>> {
        let mut request_builder = self.client.delete(uri.as_ref());
        if let Some(auth_header) = auth_token {
            request_builder = request_builder.bearer_auth(auth_header);
        }
        request_builder = request_builder.header(HEADER_SESSION_ID, session.as_ref());
        request_builder = apply_custom_headers(request_builder, custom_headers)?;
        let response = self.send(request_builder).await?;

        // if method no allowed
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            tracing::debug!("this server doesn't support deleting session");
            return Ok(());
        }
        let _response = response.error_for_status()?;
        Ok(())
    }

    pub(super) async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<reqwest::Error>> {
        let mut request = self
            .client
            .post(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        if let Some(auth_header) = auth_token {
            request = request.bearer_auth(auth_header);
        }

        request = apply_custom_headers(request, custom_headers)?;
        let session_was_attached = session_id.is_some();
        if let Some(session_id) = session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        let response = self.send(request.json(&message)).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            && let Some(header) = response.headers().get(WWW_AUTHENTICATE)
        {
            let header = header
                .to_str()
                .map_err(|_| {
                    StreamableHttpError::UnexpectedServerResponse(Cow::from(
                        "invalid www-authenticate header value",
                    ))
                })?
                .to_string();
            return Err(StreamableHttpError::AuthRequired(AuthRequiredError {
                www_authenticate_header: header,
            }));
        }
        if response.status() == reqwest::StatusCode::FORBIDDEN
            && let Some(header) = response.headers().get(WWW_AUTHENTICATE)
        {
            let header_str = header.to_str().map_err(|_| {
                StreamableHttpError::UnexpectedServerResponse(Cow::from(
                    "invalid www-authenticate header value",
                ))
            })?;
            let scope = extract_scope_from_header(header_str);
            return Err(StreamableHttpError::InsufficientScope(
                InsufficientScopeError {
                    www_authenticate_header: header_str.to_string(),
                    required_scope: scope,
                },
            ));
        }
        let status = response.status();
        if matches!(
            status,
            reqwest::StatusCode::ACCEPTED | reqwest::StatusCode::NO_CONTENT
        ) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if status == reqwest::StatusCode::NOT_FOUND && session_was_attached {
            return Err(StreamableHttpError::SessionExpired);
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .map(|ct| String::from_utf8_lossy(ct.as_bytes()).to_string());
        let is_json_response = content_type
            .as_deref()
            .is_some_and(|ct| media_type_is(ct.as_bytes(), JSON_MIME_TYPE));
        // Rate limits and non-JSON failures return without reading the body. JSON
        // server failures are read within max_json_response_size to preserve
        // their JSON-RPC error; an oversized body falls back to status metadata.
        let status_error = match (
            http_status_error(status, response.headers()),
            is_json_response,
        ) {
            (Some(error), is_json)
                if !is_json || status == reqwest::StatusCode::TOO_MANY_REQUESTS =>
            {
                return Err(error.into());
            }
            (error, _) => error,
        };
        let content_length = response.content_length();
        let session_id = response
            .headers()
            .get(HEADER_SESSION_ID)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        // A POST carrying only notifications/responses/errors leaves no request
        // outstanding, so nothing in the response is load-bearing for us.
        let awaits_no_response = matches!(
            message,
            ClientJsonRpcMessage::Notification(_)
                | ClientJsonRpcMessage::Response(_)
                | ClientJsonRpcMessage::Error(_)
        );
        // Spec requires 202 Accepted for these, but some servers return an empty 200.
        // Treat empty success responses as equivalent to Accepted.
        if status.is_success() && content_length == Some(0) && awaits_no_response {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        // Non-success responses may carry valid JSON-RPC error payloads that
        // should be surfaced as McpError rather than lost in TransportSend.
        if !status.is_success() {
            let content_type_header = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .cloned();
            // A 401/403 without a challenge (those with one returned above)
            // must keep its status rather than pass as an ordinary JSON-RPC
            // error, matching `legacy_discover_response`.
            let is_auth_failure = matches!(
                status,
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            );
            // JSON-RPC errors need the same complete-body limit as success
            // messages. Non-JSON error bodies and unchallenged 401/403 responses
            // are diagnostics: retain only a prefix without buffering a full body.
            let body = if is_json_response && !is_auth_failure {
                match read_bounded_body(
                    response.bytes_stream(),
                    content_length,
                    limits.max_json_response_size,
                )
                .await
                {
                    Ok(raw_body) => {
                        let prefix_bytes = (raw_body.len() > limits.max_error_response_size)
                            .then(|| raw_body[..limits.max_error_response_size].to_vec());
                        let full_body = decode_error_body(
                            raw_body,
                            content_type_header.clone(),
                            limits.max_error_response_size,
                        )
                        .await;
                        if let Some(error_message) = parse_json_rpc_error(&full_body) {
                            // Must precede returning the raw JSON-RPC error, which
                            // would forward a discover rejection with an id the
                            // lifecycle cannot correlate.
                            if let Some(response) = legacy_discover_response(
                                &message,
                                session_was_attached,
                                status,
                                &full_body,
                            ) {
                                return Ok(response);
                            }
                            return Ok(StreamableHttpPostResponse::Json(error_message, session_id));
                        }
                        tracing::warn!(
                            "HTTP {status}: could not parse JSON body as a JSON-RPC error"
                        );
                        match prefix_bytes {
                            Some(prefix) => {
                                decode_error_body(
                                    prefix,
                                    content_type_header,
                                    limits.max_error_response_size,
                                )
                                .await
                            }
                            None => full_body,
                        }
                    }
                    Err(error @ StreamableHttpError::ResponseBodyTooLarge { .. }) => {
                        return Err(status_error.map(StreamableHttpError::from).unwrap_or(error));
                    }
                    Err(StreamableHttpError::Client(_)) => {
                        truncated_read_failure(limits.max_error_response_size)
                    }
                    Err(error) => return Err(error),
                }
            } else {
                match read_truncated_body(response.bytes_stream(), limits.max_error_response_size)
                    .await
                {
                    Ok(prefix) => {
                        decode_error_body(
                            prefix,
                            content_type_header,
                            limits.max_error_response_size,
                        )
                        .await
                    }
                    Err(StreamableHttpError::Client(_)) => {
                        truncated_read_failure(limits.max_error_response_size)
                    }
                    Err(error) => return Err(error),
                }
            };
            if let Some(response) =
                legacy_discover_response(&message, session_was_attached, status, &body)
            {
                return Ok(response);
            }
            if let Some(error) = status_error {
                return Err(error.into());
            }
            return Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                format!("HTTP {status}: {body}"),
            )));
        }
        match content_type.as_deref() {
            Some(ct) if media_type_is(ct.as_bytes(), EVENT_STREAM_MIME_TYPE) => {
                let event_stream =
                    bounded_sse_stream(response.bytes_stream(), limits.max_sse_event_size);
                Ok(StreamableHttpPostResponse::Sse(event_stream, session_id))
            }
            Some(ct) if media_type_is(ct.as_bytes(), JSON_MIME_TYPE) => {
                // A notification/response/error POST does not await a JSON-RPC
                // reply. Treat an unusable JSON body as Accepted. A request
                // still needs a reply; the same body is an error so the worker
                // does not wait on SSE forever.
                let body = read_bounded_body(
                    response.bytes_stream(),
                    content_length,
                    limits.max_json_response_size,
                )
                .await?;
                match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                    Ok(parsed) => Ok(StreamableHttpPostResponse::Json(parsed, session_id)),
                    Err(e) if awaits_no_response => {
                        tracing::warn!(
                            "could not parse JSON response as ServerJsonRpcMessage, treating as accepted: {e}"
                        );
                        Ok(StreamableHttpPostResponse::Accepted)
                    }
                    Err(e) => Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                        json_rpc_parse_error_message(&e, &body),
                    ))),
                }
            }
            // Neither JSON nor SSE. A POST that awaits no response needs nothing
            // from the body, so accept any 2xx rather than failing the send on an
            // unexpected or absent Content-Type. This covers servers that answer
            // `notifications/initialized` with 200 instead of 202, and a chunked
            // empty body, where an absent Content-Length stops the check above
            // from firing.
            _ if awaits_no_response => {
                tracing::warn!(
                    "ignoring unexpected content type {content_type:?} on a POST that awaits no response"
                );
                Ok(StreamableHttpPostResponse::Accepted)
            }
            _ => {
                // unexpected content type
                tracing::error!("unexpected content type: {:?}", content_type);
                Err(StreamableHttpError::UnexpectedContentType(content_type))
            }
        }
    }
}

impl StreamableHttpClient for reqwest::Client {
    type Error = reqwest::Error;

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
        HttpSender::new(self)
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

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        HttpSender::new(self)
            .delete_session(uri, session, auth_token, custom_headers)
            .await
    }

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
        HttpSender::new(self)
            .post_message(uri, message, session_id, auth_token, custom_headers, limits)
            .await
    }
}

impl StreamableHttpClientTransport<reqwest::Client> {
    /// Creates a new transport using reqwest with the specified URI.
    ///
    /// This is a convenience method that creates a transport using the default
    /// reqwest client. This method is only available when the
    /// `transport-streamable-http-client-reqwest` feature is enabled.
    ///
    /// # Arguments
    ///
    /// * `uri` - The server URI to connect to
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rmcp::transport::StreamableHttpClientTransport;
    ///
    /// // Enable the reqwest feature in Cargo.toml:
    /// // rmcp = { version = "0.5", features = ["transport-streamable-http-client-reqwest"] }
    ///
    /// let transport = StreamableHttpClientTransport::from_uri("http://localhost:8000/mcp");
    /// ```
    ///
    /// # Redirects
    ///
    /// The default client follows same-origin 307 and 308 redirects, up to 10
    /// hops. A 301, 302 or 303, or a redirect to another origin, returns an
    /// error. A 308 does not change the stored URI; each followed redirect is
    /// logged at `debug` level with its old and new path. To use another redirect
    /// policy, pass your own `reqwest::Client` to [`with_client`](Self::with_client).
    ///
    /// # Feature requirement
    ///
    /// This method requires the `transport-streamable-http-client-reqwest` feature.
    pub fn from_uri(uri: impl Into<Arc<str>>) -> Self {
        StreamableHttpClientTransport::with_client(
            Self::default_http_client(),
            StreamableHttpClientTransportConfig {
                uri: uri.into(),
                auth_header: None,
                ..Default::default()
            },
        )
    }

    /// Build this transport form a config
    ///
    /// # Arguments
    ///
    /// * `config` - The config to use with this transport
    ///
    /// Uses the same default client as [`from_uri`](Self::from_uri), including
    /// its redirect handling.
    pub fn from_config(config: StreamableHttpClientTransportConfig) -> Self {
        StreamableHttpClientTransport::with_client(Self::default_http_client(), config)
    }

    /// Build the default reqwest client for this transport.
    ///
    /// Disables idle connection pooling to avoid ~40 ms stalls caused by
    /// TCP Delayed ACK on Linux when the previous response body was not
    /// fully consumed before the pool attempts to reuse the connection.
    ///
    /// Redirects follow [`same_origin_redirect_policy`].
    pub(super) fn default_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .redirect(same_origin_redirect_policy())
            .build()
            .expect("failed to build default reqwest client")
    }
}

/// Maximum number of redirects the default client follows for one request.
const MAX_REDIRECTS: usize = 10;

/// Redirect policy for the default client.
///
/// Only same-origin 307 and 308 redirects are followed, up to
/// [`MAX_REDIRECTS`] hops. Those keep the method and body, so the JSON-RPC
/// message reaches the new location intact. A 301, 302 or 303 would turn a
/// POST into a bodyless GET and lose the message, and a cross-origin redirect
/// would replay the session id and caller-supplied custom headers to another
/// host, so both are returned to the caller as the redirect response instead.
/// A followed 308 does not update the stored URI, so each request still
/// starts at the configured one. Each followed hop is logged at `debug` level
/// so a caller can find the URI to configure instead.
fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let preserves_body = matches!(
            attempt.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|original| original.origin() == attempt.url().origin());
        if !preserves_body || !same_origin {
            attempt.stop()
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(format!("exceeded {MAX_REDIRECTS} redirects"))
        } else {
            // Only paths are logged: the origin is unchanged, and a query
            // string may carry credentials.
            tracing::debug!(
                status = %attempt.status(),
                from = attempt.previous().last().map(|url| url.path()).unwrap_or_default(),
                to = attempt.url().path(),
                "following same-origin redirect"
            );
            attempt.follow()
        }
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{http_status_error, parse_json_rpc_error};
    use crate::{
        model::{ClientJsonRpcMessage, ClientRequest, JsonRpcMessage, PingRequest, RequestId},
        transport::streamable_http_client::{AuthRequiredError, InsufficientScopeError},
    };

    #[rstest]
    #[case::opaque_parameter(b"text/event-stream; note=\"\xff\"", true)]
    #[case::non_ascii_essence(b"text/event-stream\xff; charset=utf-8", false)]
    fn response_media_type_essence_bytes(#[case] value: &[u8], #[case] expected: bool) {
        assert_eq!(super::media_type_is(value, "text/event-stream"), expected);
    }

    async fn media_type_server(
        content_type: Option<&'static str>,
        status: http::StatusCode,
        body: &'static str,
    ) -> anyhow::Result<(
        std::sync::Arc<str>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    )> {
        use axum::{Router, body::Body, routing::any};

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let uri = format!("http://{}/mcp", listener.local_addr()?).into();
        let server = tokio::spawn(async move {
            let app = Router::new().route(
                "/mcp",
                any(move || async move {
                    let mut response = http::Response::new(Body::from(body));
                    *response.status_mut() = status;
                    if let Some(content_type) = content_type {
                        response.headers_mut().insert(
                            http::header::CONTENT_TYPE,
                            http::HeaderValue::from_static(content_type),
                        );
                    }
                    response
                }),
            );
            axum::serve(listener, app).await
        });
        Ok((uri, server))
    }

    #[rstest]
    #[case::json(Some("application/json"), 200, "json")]
    #[case::json_parameters(Some("application/json; charset=utf-8"), 200, "json")]
    #[case::json_case(Some("Application/JSON"), 200, "json")]
    #[case::json_ows(Some("application/json \t; charset=utf-8"), 200, "json")]
    #[case::json_suffix(Some("application/jsonx"), 200, "unexpected")]
    #[case::json_sequence(Some("application/json-seq"), 200, "unexpected")]
    #[case::json_list(Some("application/json, text/event-stream"), 200, "unexpected")]
    #[case::sse(Some("text/event-stream"), 200, "sse")]
    #[case::sse_case(Some("Text/Event-Stream; charset=utf-8"), 200, "sse")]
    #[case::sse_suffix(Some("text/event-streaming"), 200, "unexpected")]
    #[case::missing(None, 200, "unexpected")]
    #[case::server_error_case(Some("Application/JSON; charset=utf-8"), 503, "json")]
    #[case::server_error_suffix(Some("application/jsonx"), 503, "status")]
    #[case::rate_limit_case(Some("Application/JSON"), 429, "status")]
    #[tokio::test]
    async fn post_response_media_types(
        #[case] content_type: Option<&'static str>,
        #[case] status: u16,
        #[case] expected: &str,
    ) -> anyhow::Result<()> {
        use futures::StreamExt;

        use crate::transport::streamable_http_client::{
            StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
        };
        let body = if expected == "sse" {
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n"
        } else {
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"upstream error"}}"#
        };
        let (uri, server) =
            media_type_server(content_type, http::StatusCode::from_u16(status)?, body).await?;
        let message = ClientJsonRpcMessage::request(
            ClientRequest::PingRequest(PingRequest::default()),
            RequestId::Number(1),
        );
        let response = reqwest::Client::new()
            .post_message(uri, message, None, None, Default::default())
            .await;
        server.abort();
        match (expected, response) {
            ("json", Ok(StreamableHttpPostResponse::Json(JsonRpcMessage::Error(error), _))) => {
                anyhow::ensure!(error.id == Some(RequestId::Number(1)));
                anyhow::ensure!(error.error.message == "upstream error");
            }
            ("sse", Ok(StreamableHttpPostResponse::Sse(mut stream, _))) => {
                let event = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("missing SSE event"))??;
                anyhow::ensure!(
                    event
                        .data
                        .as_deref()
                        .is_some_and(|data| data.contains("jsonrpc"))
                );
            }
            ("unexpected", Err(StreamableHttpError::UnexpectedContentType(actual))) => {
                anyhow::ensure!(actual.as_deref() == content_type);
            }
            ("status", Err(StreamableHttpError::HttpStatus(error))) => {
                anyhow::ensure!(error.status == status);
            }
            _ => anyhow::bail!(
                "unexpected response classification for {content_type:?}, HTTP {status}"
            ),
        }
        Ok(())
    }

    #[rstest]
    #[case::sse(Some("text/event-stream"), true)]
    #[case::sse_parameters(Some("text/event-stream; charset=utf-8"), true)]
    #[case::sse_case(Some("Text/Event-Stream"), true)]
    #[case::sse_ows(Some("text/event-stream \t; charset=utf-8"), true)]
    #[case::sse_suffix(Some("text/event-streaming"), false)]
    #[case::json_suffix(Some("application/jsonx"), false)]
    #[case::sse_list(Some("text/event-stream, application/json"), false)]
    #[case::missing(None, false)]
    #[tokio::test]
    async fn get_response_media_types(
        #[case] content_type: Option<&'static str>,
        #[case] accepted: bool,
    ) -> anyhow::Result<()> {
        use futures::StreamExt;

        use crate::transport::streamable_http_client::{StreamableHttpClient, StreamableHttpError};
        let (uri, server) =
            media_type_server(content_type, http::StatusCode::OK, "data: ping\n\n").await?;
        let response = reqwest::Client::new()
            .get_stream(uri, None, None, None, Default::default())
            .await;
        server.abort();
        match response {
            Ok(mut stream) => {
                anyhow::ensure!(accepted, "must reject {content_type:?}");
                let event = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("missing SSE event"))??;
                anyhow::ensure!(event.data.as_deref() == Some("ping"));
            }
            Err(StreamableHttpError::UnexpectedContentType(actual)) => {
                anyhow::ensure!(!accepted, "must accept {content_type:?}");
                anyhow::ensure!(actual.as_deref() == content_type);
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    #[test]
    fn http_status_error_classifies_only_429_and_5xx() {
        let headers = http::HeaderMap::new();
        for code in 100..=599 {
            let error = http_status_error(http::StatusCode::from_u16(code).unwrap(), &headers);
            assert_eq!(error.is_some(), code == 429 || code >= 500, "HTTP {code}");
            if let Some(error) = error {
                assert_eq!(error.status, code);
                assert_eq!(error.retry_after, None);
            }
        }
    }

    #[rstest]
    #[case::delay_seconds(b"17".to_vec(), true)]
    #[case::http_date(b"Fri, 23 Oct 2026 12:00:00 GMT".to_vec(), true)]
    #[case::empty(Vec::new(), true)]
    #[case::non_ascii_utf8("é".as_bytes().to_vec(), true)]
    #[case::at_limit("a".repeat(128).into_bytes(), true)]
    #[case::over_limit("a".repeat(129).into_bytes(), false)]
    #[case::limit_counts_bytes_not_chars("é".repeat(65).into_bytes(), false)]
    #[case::invalid_utf8(b"\xff".to_vec(), false)]
    fn http_status_error_retains_only_bounded_utf8_retry_after(
        #[case] value: Vec<u8>,
        #[case] retained: bool,
    ) {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_bytes(&value).unwrap(),
        );
        let error = http_status_error(http::StatusCode::SERVICE_UNAVAILABLE, &headers).unwrap();
        assert_eq!(
            error.retry_after,
            retained.then(|| String::from_utf8(value).unwrap())
        );
    }

    #[test]
    fn auth_required_error_new() {
        let err = AuthRequiredError::new("Bearer realm=\"test\"".to_string());
        assert_eq!(err.www_authenticate_header, "Bearer realm=\"test\"");
    }

    #[test]
    fn insufficient_scope_error_can_upgrade() {
        let with_scope = InsufficientScopeError::new(
            "Bearer scope=\"admin\"".to_string(),
            Some("admin".to_string()),
        );
        assert!(with_scope.can_upgrade());
        assert_eq!(with_scope.get_required_scope(), Some("admin"));

        let without_scope =
            InsufficientScopeError::new("Bearer error=\"insufficient_scope\"".to_string(), None);
        assert!(!without_scope.can_upgrade());
        assert_eq!(without_scope.get_required_scope(), None);
    }

    #[test]
    fn parse_json_rpc_error_returns_error_variant() {
        let body =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"Invalid Request"}}"#;
        assert!(matches!(
            parse_json_rpc_error(body),
            Some(JsonRpcMessage::Error(_))
        ));
    }

    #[rstest]
    #[case::non_error_request(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)]
    #[case::notification(
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#
    )]
    #[case::plain_text("not json at all")]
    #[case::empty("")]
    #[case::truncated_json(r#"{"broken":"#)]
    fn parse_json_rpc_error_rejects_non_error_bodies(#[case] body: &str) {
        assert!(parse_json_rpc_error(body).is_none());
    }

    #[tokio::test]
    async fn post_sse_response_honors_configured_event_limit() -> anyhow::Result<()> {
        use std::{collections::HashMap, net::SocketAddr, sync::Arc};

        use axum::{Router, routing::post};
        use futures::StreamExt;

        use crate::transport::streamable_http_client::{
            StreamableHttpClient, StreamableHttpPostResponse,
        };

        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let app = Router::new().route(
                "/mcp",
                post(|| async {
                    (
                        [(http::header::CONTENT_TYPE, "text/event-stream")],
                        "data: this event is too large\n",
                    )
                }),
            );
            axum::serve(listener, app).await
        });
        let message = ClientJsonRpcMessage::request(
            ClientRequest::PingRequest(PingRequest::default()),
            RequestId::Number(1),
        );
        let client = reqwest::Client::new();

        let response = client
            .post_message_with_max_sse_event_size(
                Arc::<str>::from(format!("http://{addr}/mcp")),
                message,
                None,
                None,
                HashMap::new(),
                16,
            )
            .await?;
        let StreamableHttpPostResponse::Sse(mut stream, _) = response else {
            anyhow::bail!("expected SSE response");
        };
        let error = stream.next().await.unwrap().unwrap_err();

        server.abort();
        assert!(error.to_string().contains("maximum size of 16 bytes"));
        Ok(())
    }

    #[tokio::test]
    async fn default_http_client_does_not_leak_custom_headers_to_redirect_target()
    -> anyhow::Result<()> {
        use std::{collections::HashMap, net::SocketAddr, sync::Arc};

        use axum::{
            Router, extract::State, http::StatusCode, response::IntoResponse, routing::post,
        };
        use http::{HeaderMap, HeaderName, HeaderValue, header::LOCATION};
        use tokio::sync::Mutex;

        use super::StreamableHttpClientTransport;
        use crate::transport::streamable_http_client::{StreamableHttpClient, StreamableHttpError};

        const API_KEY_HEADER: &str = "x-api-key";
        const API_KEY_VALUE: &str = "secret";

        type CapturedHeader = Arc<Mutex<Option<String>>>;

        #[derive(Clone)]
        struct RedirectState {
            location: String,
            captured_header: CapturedHeader,
        }

        async fn capture_api_key_header(headers: &HeaderMap, captured_header: &CapturedHeader) {
            if let Some(value) = headers
                .get(API_KEY_HEADER)
                .and_then(|value| value.to_str().ok())
            {
                *captured_header.lock().await = Some(value.to_owned());
            }
        }

        async fn redirect_handler(
            State(state): State<RedirectState>,
            headers: HeaderMap,
        ) -> impl IntoResponse {
            capture_api_key_header(&headers, &state.captured_header).await;

            (
                StatusCode::TEMPORARY_REDIRECT,
                [(LOCATION, state.location)],
                "",
            )
        }

        async fn redirected_handler(
            State(captured_header): State<CapturedHeader>,
            headers: HeaderMap,
        ) -> impl IntoResponse {
            capture_api_key_header(&headers, &captured_header).await;

            (
                StatusCode::OK,
                [(http::header::CONTENT_TYPE, "application/json")],
                r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            )
        }

        let redirected_header = Arc::new(Mutex::new(None));
        let redirected_listener =
            tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let redirected_addr = redirected_listener.local_addr()?;
        let redirected_server = tokio::spawn({
            let redirected_header = redirected_header.clone();
            async move {
                let app = Router::new()
                    .route("/capture", post(redirected_handler))
                    .with_state(redirected_header);
                axum::serve(redirected_listener, app).await
            }
        });

        let original_header = Arc::new(Mutex::new(None));
        let redirect_listener =
            tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let redirect_addr = redirect_listener.local_addr()?;
        let redirect_server = tokio::spawn({
            let state = RedirectState {
                location: format!("http://{redirected_addr}/capture"),
                captured_header: original_header.clone(),
            };
            async move {
                let app = Router::new()
                    .route("/mcp", post(redirect_handler))
                    .with_state(state);
                axum::serve(redirect_listener, app).await
            }
        });

        let mut custom_headers = HashMap::new();
        custom_headers.insert(
            HeaderName::from_static(API_KEY_HEADER),
            HeaderValue::from_static(API_KEY_VALUE),
        );
        let message = ClientJsonRpcMessage::request(
            ClientRequest::PingRequest(PingRequest::default()),
            RequestId::Number(1),
        );

        let client = StreamableHttpClientTransport::<reqwest::Client>::default_http_client();
        let result = client
            .post_message(
                Arc::<str>::from(format!("http://{redirect_addr}/mcp")),
                message,
                None,
                None,
                custom_headers,
            )
            .await;

        assert!(
            matches!(
                result,
                Err(StreamableHttpError::UnexpectedServerResponse(_))
            ),
            "redirect response should be returned to the transport, got {result:?}"
        );
        assert_eq!(original_header.lock().await.as_deref(), Some(API_KEY_VALUE));
        assert!(
            redirected_header.lock().await.is_none(),
            "custom headers should not be sent to redirect targets"
        );

        redirect_server.abort();
        redirected_server.abort();

        Ok(())
    }

    /// What the redirect target saw for a single request.
    #[derive(Debug)]
    struct CapturedRequest {
        method: String,
        body: Vec<u8>,
        session_id: Option<String>,
        authorization: Option<String>,
        api_key: Option<String>,
    }

    /// Serves `POST /mcp` with a redirect of `status` to `/v2/mcp` on the same
    /// origin, and records every request that reaches `/v2/mcp`.
    async fn spawn_same_origin_redirect_server(
        status: http::StatusCode,
    ) -> anyhow::Result<(
        std::net::SocketAddr,
        std::sync::Arc<tokio::sync::Mutex<Vec<CapturedRequest>>>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    )> {
        use std::{net::SocketAddr, sync::Arc};

        use axum::{
            Router,
            body::Bytes,
            extract::State,
            response::IntoResponse,
            routing::{any, post},
        };
        use http::{HeaderMap, Method, header::LOCATION};
        use tokio::sync::Mutex;

        use crate::transport::common::http_header::HEADER_SESSION_ID;

        type Captured = Arc<Mutex<Vec<CapturedRequest>>>;

        fn header(headers: &HeaderMap, name: &str) -> Option<String> {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        }

        async fn target_handler(
            State(captured): State<Captured>,
            method: Method,
            headers: HeaderMap,
            body: Bytes,
        ) -> impl IntoResponse {
            captured.lock().await.push(CapturedRequest {
                method: method.to_string(),
                body: body.to_vec(),
                session_id: header(&headers, HEADER_SESSION_ID),
                authorization: header(&headers, http::header::AUTHORIZATION.as_str()),
                api_key: header(&headers, "x-api-key"),
            });
            (
                http::StatusCode::OK,
                [(http::header::CONTENT_TYPE, "application/json")],
                r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            )
        }

        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let addr = listener.local_addr()?;
        let location = format!("http://{addr}/v2/mcp");
        let captured: Captured = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                "/mcp",
                post(move || {
                    let location = location.clone();
                    async move { (status, [(LOCATION, location)], "") }
                }),
            )
            .route("/v2/mcp", any(target_handler))
            .with_state(captured.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok((addr, captured, server))
    }

    fn ping_message() -> ClientJsonRpcMessage {
        ClientJsonRpcMessage::request(
            ClientRequest::PingRequest(PingRequest::default()),
            RequestId::Number(1),
        )
    }

    #[rstest]
    #[case::temporary_redirect(http::StatusCode::TEMPORARY_REDIRECT)]
    #[case::permanent_redirect(http::StatusCode::PERMANENT_REDIRECT)]
    #[tokio::test]
    async fn default_http_client_follows_same_origin_body_preserving_redirect(
        #[case] status: http::StatusCode,
    ) -> anyhow::Result<()> {
        use std::{collections::HashMap, sync::Arc};

        use http::{HeaderName, HeaderValue};

        use super::StreamableHttpClientTransport;
        use crate::transport::streamable_http_client::{
            StreamableHttpClient, StreamableHttpPostResponse,
        };

        let (addr, captured, server) = spawn_same_origin_redirect_server(status).await?;
        let mut custom_headers = HashMap::new();
        custom_headers.insert(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_static("secret"),
        );
        let message = ping_message();
        let expected_body = serde_json::to_value(&message)?;

        let client = StreamableHttpClientTransport::<reqwest::Client>::default_http_client();
        let result = client
            .post_message(
                Arc::<str>::from(format!("http://{addr}/mcp")),
                message,
                Some(Arc::from("session-1")),
                Some("token".to_owned()),
                custom_headers,
            )
            .await;
        server.abort();

        assert!(
            matches!(result, Ok(StreamableHttpPostResponse::Json(..))),
            "same-origin {status} should be followed, got {result:?}"
        );
        let captured = captured.lock().await;
        assert_eq!(captured.len(), 1, "target should be hit exactly once");
        let request = &captured[0];
        assert_eq!(request.method, "POST", "{status} must keep the method");
        // reqwest can only replay a reusable body on 307/308; the JSON-RPC
        // message must arrive intact, not empty.
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.body)?,
            expected_body,
            "{status} must replay the JSON-RPC body"
        );
        assert_eq!(request.session_id.as_deref(), Some("session-1"));
        assert_eq!(request.authorization.as_deref(), Some("Bearer token"));
        assert_eq!(request.api_key.as_deref(), Some("secret"));
        Ok(())
    }

    #[tokio::test]
    async fn default_http_client_stops_redirect_loop() -> anyhow::Result<()> {
        use std::{
            collections::HashMap,
            net::SocketAddr,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };

        use axum::{Router, routing::post};
        use http::header::LOCATION;

        use super::{MAX_REDIRECTS, StreamableHttpClientTransport};
        use crate::transport::streamable_http_client::{StreamableHttpClient, StreamableHttpError};

        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let addr = listener.local_addr()?;
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/mcp",
            post({
                let hits = hits.clone();
                move || {
                    hits.fetch_add(1, Ordering::SeqCst);
                    async {
                        (
                            http::StatusCode::TEMPORARY_REDIRECT,
                            [(LOCATION, "/mcp")],
                            "",
                        )
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let client = StreamableHttpClientTransport::<reqwest::Client>::default_http_client();
        let result = client
            .post_message(
                Arc::<str>::from(format!("http://{addr}/mcp")),
                ping_message(),
                None,
                None,
                HashMap::new(),
            )
            .await;
        server.abort();

        assert!(
            matches!(&result, Err(StreamableHttpError::Client(error)) if error.is_redirect()),
            "redirect loop should end in a redirect error, got {result:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), MAX_REDIRECTS + 1);
        Ok(())
    }

    #[rstest]
    #[case::moved_permanently(http::StatusCode::MOVED_PERMANENTLY)]
    #[case::found(http::StatusCode::FOUND)]
    #[case::see_other(http::StatusCode::SEE_OTHER)]
    #[tokio::test]
    async fn default_http_client_does_not_follow_method_rewriting_redirect(
        #[case] status: http::StatusCode,
    ) -> anyhow::Result<()> {
        use std::{collections::HashMap, sync::Arc};

        use super::StreamableHttpClientTransport;
        use crate::transport::streamable_http_client::{StreamableHttpClient, StreamableHttpError};

        let (addr, captured, server) = spawn_same_origin_redirect_server(status).await?;

        let client = StreamableHttpClientTransport::<reqwest::Client>::default_http_client();
        let result = client
            .post_message(
                Arc::<str>::from(format!("http://{addr}/mcp")),
                ping_message(),
                None,
                None,
                HashMap::new(),
            )
            .await;
        server.abort();

        // Following would turn the POST into a bodyless GET, which a
        // Streamable HTTP server may accept as an SSE stream request, so the
        // message would be lost silently.
        assert!(
            matches!(
                &result,
                Err(StreamableHttpError::UnexpectedServerResponse(message))
                    if message.contains(status.as_str())
            ),
            "{status} should surface as an error, got {result:?}"
        );
        assert!(
            captured.lock().await.is_empty(),
            "{status} must not be followed"
        );
        Ok(())
    }
}
