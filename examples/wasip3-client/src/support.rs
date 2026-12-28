//! Response handling shared with rmcp's built-in Streamable HTTP clients.
//!
//! These are copies of crate-private helpers in rmcp's `transport/common`
//! (`client_side_http.rs`, `client_side_sse.rs` and the reqwest and Unix-socket
//! clients), so this client applies the same response limits, header rules and
//! legacy-discovery fallback as the built-in clients.

use std::borrow::Cow;

use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt, future, stream::BoxStream};
use http::{HeaderMap, HeaderName, StatusCode, header::RETRY_AFTER};
use rmcp::{
    model::{ClientJsonRpcMessage, ClientRequest, ErrorData, ServerJsonRpcMessage},
    transport::{
        common::http_header::{HEADER_LAST_EVENT_ID, HEADER_SESSION_ID},
        streamable_http_client::{
            HttpStatusError, SseError, StreamableHttpError, StreamableHttpPostResponse,
        },
    },
};
use sse_stream::{Sse, SseStream};

/// Compare the media-type essence of a `Content-Type` value against `expected`,
/// ignoring case and parameters such as `; charset=utf-8`.
pub fn media_type_is(value: &[u8], expected: &str) -> bool {
    value
        .split(|byte| *byte == b';')
        .next()
        .and_then(|essence| std::str::from_utf8(essence).ok())
        .is_some_and(|essence| {
            essence
                .trim_matches([' ', '\t'])
                .eq_ignore_ascii_case(expected)
        })
}

/// Read a complete body, failing as soon as it exceeds `max_size` bytes.
pub async fn read_bounded_body<S, E>(
    stream: S,
    content_length: Option<u64>,
    max_size: usize,
) -> Result<Vec<u8>, StreamableHttpError<E>>
where
    S: Stream<Item = Result<Bytes, E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    if content_length.is_some_and(|length| length > max_size as u64) {
        return Err(StreamableHttpError::ResponseBodyTooLarge { max_size });
    }

    futures::pin_mut!(stream);
    let mut body = Vec::new();
    while let Some(chunk) = stream
        .try_next()
        .await
        .map_err(StreamableHttpError::Client)?
    {
        if chunk.len() > max_size - body.len() {
            return Err(StreamableHttpError::ResponseBodyTooLarge { max_size });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Read at most `max_size` bytes of a diagnostic body and drop the rest.
///
/// The result may be incomplete, so it must never be parsed as a JSON-RPC
/// message.
pub async fn read_truncated_body<S, E>(
    stream: S,
    max_size: usize,
) -> Result<Vec<u8>, StreamableHttpError<E>>
where
    S: Stream<Item = Result<Bytes, E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    let mut body = Vec::new();
    futures::pin_mut!(stream);
    while body.len() < max_size {
        let Some(chunk) = stream
            .try_next()
            .await
            .map_err(StreamableHttpError::Client)?
        else {
            break;
        };
        let count = chunk.len().min(max_size - body.len());
        body.extend_from_slice(&chunk[..count]);
    }
    Ok(body)
}

const BODY_READ_FAILURE: &str = "<failed to read response body>";

/// Diagnostic used when an error body could not be read.
pub fn truncated_read_failure(max_error_response_size: usize) -> Vec<u8> {
    BODY_READ_FAILURE.as_bytes()[..BODY_READ_FAILURE.len().min(max_error_response_size)].to_vec()
}

/// Headers the client sets itself, which custom headers must not override.
/// `MCP-Protocol-Version` is allowed because the transport injects it as a
/// custom header once a version is negotiated.
const RESERVED_HEADERS: &[&str] = &["accept", HEADER_SESSION_ID, HEADER_LAST_EVENT_ID];

/// Returns the header name as the error if it is reserved.
pub fn validate_custom_header(name: &HeaderName) -> Result<(), String> {
    if RESERVED_HEADERS
        .iter()
        .any(|reserved| name.as_str().eq_ignore_ascii_case(reserved))
    {
        return Err(name.to_string());
    }
    Ok(())
}

/// Extract the `scope=` parameter from a `WWW-Authenticate` header value, in
/// both the quoted (`scope="a b"`) and unquoted (`scope=a`) forms.
pub fn extract_scope_from_header(header: &str) -> Option<String> {
    let scope_key = "scope=";
    let start = header.to_ascii_lowercase().find(scope_key)? + scope_key.len();
    let value = &header[start..];
    if let Some(quoted) = value.strip_prefix('"') {
        let end = quoted.find('"')?;
        return Some(quoted[..end].to_string());
    }
    let end = value
        .find(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .unwrap_or(value.len());
    (end > 0).then(|| value[..end].to_string())
}

/// Map rate limits and server errors to [`HttpStatusError`], keeping
/// `Retry-After` so callers can decide when to retry.
pub fn http_status_error(status: StatusCode, headers: &HeaderMap) -> Option<HttpStatusError> {
    if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
        return None;
    }
    let retry_after = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    Some(HttpStatusError::new(status.as_u16(), retry_after))
}

/// Bytes of an unusable JSON body kept in the error message.
const JSON_RPC_BODY_PREVIEW_LEN: usize = 256;

/// Error message for a JSON body that is not a JSON-RPC message, with a short
/// preview so empty, HTML and `{}` bodies can be told apart.
pub fn json_rpc_parse_error_message(error: &serde_json::Error, body: &[u8]) -> String {
    let preview = if body.is_empty() {
        Cow::Borrowed("<empty>")
    } else {
        let lossy = String::from_utf8_lossy(body);
        let mut end = lossy.len().min(JSON_RPC_BODY_PREVIEW_LEN);
        while !lossy.is_char_boundary(end) {
            end -= 1;
        }
        Cow::Owned(lossy[..end].to_owned())
    };
    format!("could not parse JSON response as ServerJsonRpcMessage: {error}: {preview}")
}

/// Turn a sessionless `server/discover` rejection into a JSON-RPC error that
/// rmcp's lifecycle can correlate, so `ClientLifecycleMode::Auto` falls back to
/// `initialize` on servers that predate discovery. The server's own JSON-RPC
/// error is kept when there is one; otherwise `invalid_request` is synthesized,
/// as for an empty or plain-text 4xx from middleware.
pub fn legacy_discover_response(
    message: &ClientJsonRpcMessage,
    session_was_attached: bool,
    status: StatusCode,
    body: &str,
) -> Option<StreamableHttpPostResponse> {
    if session_was_attached
        || !status.is_client_error()
        || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
    {
        return None;
    }
    let ClientJsonRpcMessage::Request(request) = message else {
        return None;
    };
    if !matches!(request.request, ClientRequest::DiscoverRequest(_)) {
        return None;
    }
    let error = match serde_json::from_str::<ServerJsonRpcMessage>(body) {
        Ok(ServerJsonRpcMessage::Error(error)) => error.error,
        _ => ErrorData::invalid_request(
            format!("server/discover rejected with HTTP {status}: {body}"),
            None,
        ),
    };
    Some(StreamableHttpPostResponse::Json(
        ServerJsonRpcMessage::error(error, Some(request.id.clone())),
        None,
    ))
}

#[derive(Debug, thiserror::Error)]
enum BoundedSseError {
    #[error(transparent)]
    Source(Box<dyn std::error::Error + Send + Sync>),
    #[error("SSE event exceeded the maximum size of {max_size} bytes")]
    EventTooLarge { max_size: usize },
}

/// Parse an SSE body, failing once a single event exceeds `max_event_size`
/// bytes instead of buffering it.
pub fn bounded_sse_stream<S, E>(
    stream: S,
    max_event_size: usize,
) -> BoxStream<'static, Result<Sse, SseError>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let mut limiter = SseEventSizeLimiter::new(max_event_size);
    let bytes = stream
        .map(move |chunk| {
            let chunk = chunk.map_err(|error| BoundedSseError::Source(Box::new(error)))?;
            limiter
                .observe(&chunk)
                .map_err(|()| BoundedSseError::EventTooLarge {
                    max_size: max_event_size,
                })?;
            Ok(chunk)
        })
        // Stop at the first error rather than polling a failed body again.
        .scan(false, |failed, chunk: Result<Bytes, BoundedSseError>| {
            let chunk = (!*failed).then(|| {
                *failed = chunk.is_err();
                chunk
            });
            future::ready(chunk)
        });
    SseStream::from_bytes_stream(bytes).boxed()
}

/// Tracks the bytes the SSE parser would retain for the current event.
struct SseEventSizeLimiter {
    max_size: usize,
    retained_size: usize,
    line_size: usize,
    line_is_comment: bool,
    previous_was_cr: bool,
}

impl SseEventSizeLimiter {
    fn new(max_size: usize) -> Self {
        Self {
            max_size,
            retained_size: 0,
            line_size: 0,
            line_is_comment: false,
            previous_was_cr: false,
        }
    }

    fn observe(&mut self, chunk: &[u8]) -> Result<(), ()> {
        for &byte in chunk {
            if self.previous_was_cr {
                self.previous_was_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.finish_line()?;
                    self.previous_was_cr = true;
                }
                b'\n' => self.finish_line()?,
                _ => {
                    if self.line_size == 0 {
                        self.line_is_comment = byte == b':';
                    }
                    self.line_size = self.line_size.saturating_add(1);
                    self.check_limit()?;
                }
            }
        }
        Ok(())
    }

    fn finish_line(&mut self) -> Result<(), ()> {
        if self.line_size == 0 {
            // A blank line ends the event.
            self.retained_size = 0;
        } else if !self.line_is_comment {
            // The parser joins multiple data fields with a newline.
            self.retained_size = self
                .retained_size
                .saturating_add(self.line_size)
                .saturating_add(1);
        }
        self.line_size = 0;
        self.line_is_comment = false;
        self.check_limit()
    }

    fn check_limit(&self) -> Result<(), ()> {
        if self.retained_size.saturating_add(self.line_size) > self.max_size {
            Err(())
        } else {
            Ok(())
        }
    }
}
