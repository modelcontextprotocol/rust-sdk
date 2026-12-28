//! A [`StreamableHttpClient`] backed by the `wasi:http` p3 `client.send` import.
//!
//! Response handling follows rmcp's built-in reqwest and Unix-socket clients:
//! auth challenges, session expiry, rate limits, JSON-RPC errors carried by
//! HTTP errors, the legacy-discovery fallback, and the transport's response
//! size limits.

use std::{borrow::Cow, collections::HashMap, sync::Arc};

use bytes::Bytes;
use futures::{Stream, TryStreamExt, stream::BoxStream};
use http::{
    HeaderName, HeaderValue, Method, Request, Response, StatusCode,
    header::{ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, WWW_AUTHENTICATE},
    request::Builder,
};
use http_body_util::{BodyExt, Full};
use rmcp::{
    model::{ClientJsonRpcMessage, JsonRpcMessage, ServerJsonRpcMessage},
    transport::{
        common::http_header::{
            EVENT_STREAM_MIME_TYPE, HEADER_LAST_EVENT_ID, HEADER_SESSION_ID, JSON_MIME_TYPE,
        },
        streamable_http_client::{
            AuthRequiredError, InsufficientScopeError, SseError, StreamableHttpClient,
            StreamableHttpError, StreamableHttpPostResponse, StreamableHttpResponseLimits,
        },
    },
};
use sse_stream::Sse;
use wasip3::{
    http::{client, types::ErrorCode},
    http_compat::{IncomingResponseBody, http_from_wasi_response, http_into_wasi_request},
};

use crate::support::{
    bounded_sse_stream, extract_scope_from_header, http_status_error, json_rpc_parse_error_message,
    legacy_discover_response, media_type_is, read_bounded_body, read_truncated_body,
    truncated_read_failure, validate_custom_header,
};

#[derive(Debug, thiserror::Error)]
pub enum WasiHttpError {
    #[error("wasi:http error: {0:?}")]
    Wasi(ErrorCode),
    #[error("HTTP error: {0}")]
    Http(#[from] http::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

type Error = StreamableHttpError<WasiHttpError>;

/// Stateless client: every call is one `wasi:http/client.send`.
#[derive(Clone, Default)]
pub struct WasiHttpClient;

async fn send(request: Request<Full<Bytes>>) -> Result<Response<IncomingResponseBody>, Error> {
    let response = async {
        let response = client::send(http_into_wasi_request(request)?).await?;
        http_from_wasi_response(response)
    };
    response
        .await
        .map_err(|error| StreamableHttpError::Client(WasiHttpError::Wasi(error)))
}

fn body_stream(
    response: Response<IncomingResponseBody>,
) -> impl Stream<Item = Result<Bytes, WasiHttpError>> + Send + 'static {
    response
        .into_body()
        .into_data_stream()
        .map_err(WasiHttpError::Wasi)
}

/// Start a request with the headers every endpoint shares. Custom headers may
/// not replace the ones the client manages itself.
fn request(
    method: Method,
    uri: &str,
    session_id: Option<&str>,
    auth_token: Option<String>,
    custom_headers: HashMap<HeaderName, HeaderValue>,
) -> Result<Builder, Error> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = auth_token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    for (name, value) in custom_headers {
        validate_custom_header(&name).map_err(StreamableHttpError::ReservedHeaderConflict)?;
        builder = builder.header(name, value);
    }
    if let Some(session_id) = session_id {
        builder = builder.header(HEADER_SESSION_ID, session_id);
    }
    Ok(builder)
}

fn accept_sse_or_json(builder: Builder) -> Builder {
    builder.header(
        ACCEPT,
        format!("{EVENT_STREAM_MIME_TYPE}, {JSON_MIME_TYPE}"),
    )
}

fn build(builder: Builder, body: Bytes) -> Result<Request<Full<Bytes>>, Error> {
    builder
        .body(Full::new(body))
        .map_err(|error| StreamableHttpError::Client(error.into()))
}

/// Map a 401 or 403 that carries a `WWW-Authenticate` challenge to the errors
/// rmcp's auth handling understands. Others keep their ordinary status path.
fn auth_challenge(response: &Response<IncomingResponseBody>) -> Result<(), Error> {
    let status = response.status();
    if !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Ok(());
    }
    let Some(header) = response.headers().get(WWW_AUTHENTICATE) else {
        return Ok(());
    };
    let header = header.to_str().map_err(|_| {
        StreamableHttpError::UnexpectedServerResponse(Cow::Borrowed(
            "invalid www-authenticate header value",
        ))
    })?;
    Err(if status == StatusCode::UNAUTHORIZED {
        StreamableHttpError::AuthRequired(AuthRequiredError::new(header.to_owned()))
    } else {
        StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
            header.to_owned(),
            extract_scope_from_header(header),
        ))
    })
}

fn lossy(value: &HeaderValue) -> String {
    String::from_utf8_lossy(value.as_bytes()).into_owned()
}

impl StreamableHttpClient for WasiHttpClient {
    type Error = WasiHttpError;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, Error> {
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
    ) -> Result<StreamableHttpPostResponse, Error> {
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_sse_event_size = max_sse_event_size;
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_token,
            custom_headers,
            limits,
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
    ) -> Result<StreamableHttpPostResponse, Error> {
        let body = serde_json::to_vec(&message)
            .map_err(|error| StreamableHttpError::Client(error.into()))?;
        let session_was_attached = session_id.is_some();
        let builder = request(
            Method::POST,
            &uri,
            session_id.as_deref(),
            auth_token,
            custom_headers,
        )?;
        // Without an explicit length the body is sent chunked, which some
        // servers reject.
        let builder = accept_sse_or_json(builder)
            .header(CONTENT_TYPE, JSON_MIME_TYPE)
            .header(CONTENT_LENGTH, body.len());
        let response = send(build(builder, Bytes::from(body))?).await?;

        auth_challenge(&response)?;
        let status = response.status();
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if status == StatusCode::NOT_FOUND && session_was_attached {
            return Err(StreamableHttpError::SessionExpired);
        }

        let headers = response.headers();
        let content_type = headers.get(CONTENT_TYPE).cloned();
        let content_length = headers
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let session_id = headers
            .get(HEADER_SESSION_ID)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let is_json = content_type
            .as_ref()
            .is_some_and(|ct| media_type_is(ct.as_bytes(), JSON_MIME_TYPE));

        if !status.is_success() {
            // Rate limits and non-JSON server failures return without reading
            // the body. Other JSON failures may carry a JSON-RPC error, which
            // is surfaced as the reply to the request rather than as a
            // transport failure.
            let status_error = match http_status_error(status, headers) {
                Some(error) if !is_json || status == StatusCode::TOO_MANY_REQUESTS => {
                    return Err(error.into());
                }
                error => error,
            };
            // 401/403 without a challenge keep their status.
            let is_auth_failure =
                matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
            let stream = body_stream(response);
            let body = if is_json && !is_auth_failure {
                read_bounded_body(stream, content_length, limits.max_json_response_size).await
            } else {
                read_truncated_body(stream, limits.max_error_response_size).await
            };
            let body = match body {
                Ok(body) => body,
                Err(error @ StreamableHttpError::ResponseBodyTooLarge { .. }) => {
                    return Err(status_error.map(Into::into).unwrap_or(error));
                }
                Err(StreamableHttpError::Client(_)) => {
                    truncated_read_failure(limits.max_error_response_size)
                }
                Err(error) => return Err(error),
            };
            if is_json && !is_auth_failure {
                match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                    Ok(error_message @ JsonRpcMessage::Error(_)) => {
                        // A discover rejection must be re-correlated before it
                        // is returned, or the lifecycle cannot classify it.
                        let full_body = String::from_utf8_lossy(&body);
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
                    _ => tracing::warn!(
                        "HTTP {status}: could not parse JSON body as a JSON-RPC error"
                    ),
                }
            }
            let body =
                String::from_utf8_lossy(&body[..body.len().min(limits.max_error_response_size)]);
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

        // Notifications, responses and errors leave nothing to wait for, so
        // any 2xx accepts them. The spec asks for 202, but some servers send
        // an empty 200 or an unusable body.
        let awaits_no_response = matches!(
            message,
            ClientJsonRpcMessage::Notification(_)
                | ClientJsonRpcMessage::Response(_)
                | ClientJsonRpcMessage::Error(_)
        );
        if content_length == Some(0) && awaits_no_response {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        match content_type {
            Some(ref ct) if media_type_is(ct.as_bytes(), EVENT_STREAM_MIME_TYPE) => {
                Ok(StreamableHttpPostResponse::Sse(
                    bounded_sse_stream(body_stream(response), limits.max_sse_event_size),
                    session_id,
                ))
            }
            Some(_) if is_json => {
                let body = read_bounded_body(
                    body_stream(response),
                    content_length,
                    limits.max_json_response_size,
                )
                .await?;
                match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                    Ok(message) => Ok(StreamableHttpPostResponse::Json(message, session_id)),
                    Err(error) if awaits_no_response => {
                        tracing::warn!(
                            "could not parse JSON response, treating it as accepted: {error}"
                        );
                        Ok(StreamableHttpPostResponse::Accepted)
                    }
                    Err(error) => Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                        json_rpc_parse_error_message(&error, &body),
                    ))),
                }
            }
            _ if awaits_no_response => {
                tracing::warn!(
                    "ignoring unexpected content type {content_type:?} on a POST that awaits no response"
                );
                Ok(StreamableHttpPostResponse::Accepted)
            }
            _ => Err(StreamableHttpError::UnexpectedContentType(
                content_type.as_ref().map(lossy),
            )),
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), Error> {
        let builder = request(
            Method::DELETE,
            &uri,
            Some(&session_id),
            auth_token,
            custom_headers,
        )?
        // Otherwise the empty body is sent chunked.
        .header(CONTENT_LENGTH, 0);
        let response = send(build(builder, Bytes::new())?).await?;
        match response.status() {
            // Servers may refuse to let clients end sessions.
            StatusCode::METHOD_NOT_ALLOWED => Ok(()),
            status if status.is_success() => Ok(()),
            status => Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                format!("delete_session returned {status}"),
            ))),
        }
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Error> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_token,
            custom_headers,
            StreamableHttpResponseLimits::default().max_sse_event_size,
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
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Error> {
        let session_was_attached = session_id.is_some();
        let mut builder = request(
            Method::GET,
            &uri,
            session_id.as_deref(),
            auth_token,
            custom_headers,
        )?;
        if let Some(last_event_id) = last_event_id {
            builder = builder.header(HEADER_LAST_EVENT_ID, last_event_id);
        }
        let response = send(build(accept_sse_or_json(builder), Bytes::new())?).await?;

        let status = response.status();
        if status == StatusCode::METHOD_NOT_ALLOWED {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        if status == StatusCode::NOT_FOUND && session_was_attached {
            return Err(StreamableHttpError::SessionExpired);
        }
        auth_challenge(&response)?;
        if let Some(error) = http_status_error(status, response.headers()) {
            return Err(error.into());
        }
        if !status.is_success() {
            return Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                format!("get_stream returned {status}"),
            )));
        }
        match response.headers().get(CONTENT_TYPE) {
            Some(ct)
                if media_type_is(ct.as_bytes(), EVENT_STREAM_MIME_TYPE)
                    || media_type_is(ct.as_bytes(), JSON_MIME_TYPE) => {}
            other => {
                return Err(StreamableHttpError::UnexpectedContentType(other.map(lossy)));
            }
        }
        Ok(bounded_sse_stream(
            body_stream(response),
            max_sse_event_size,
        ))
    }
}
