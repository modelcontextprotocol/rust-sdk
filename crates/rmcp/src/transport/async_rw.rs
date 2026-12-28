use std::{marker::PhantomData, sync::Arc};

use futures::SinkExt;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, DeserializeSeed, Error as _, MapAccess, Visitor},
};
use thiserror::Error;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader},
    sync::Mutex,
};
use tokio_util::{
    bytes::{Buf, BufMut, BytesMut},
    codec::{Decoder, Encoder, FramedWrite},
};

use super::{IntoTransport, Transport};
use crate::{
    model::{ErrorData, RequestId},
    service::{RxJsonRpcMessage, ServiceRole, TxJsonRpcMessage},
};

#[non_exhaustive]
pub enum TransportAdapterAsyncRW {}

impl<Role, R, W> IntoTransport<Role, std::io::Error, TransportAdapterAsyncRW> for (R, W)
where
    Role: ServiceRole,
    R: AsyncRead + Send + 'static + Unpin,
    W: AsyncWrite + Send + 'static + Unpin,
{
    fn into_transport(self) -> impl Transport<Role, Error = std::io::Error> + 'static {
        AsyncRwTransport::new(self.0, self.1)
    }
}

#[non_exhaustive]
pub enum TransportAdapterAsyncCombinedRW {}
impl<Role, S> IntoTransport<Role, std::io::Error, TransportAdapterAsyncCombinedRW> for S
where
    Role: ServiceRole,
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    fn into_transport(self) -> impl Transport<Role, Error = std::io::Error> + 'static {
        IntoTransport::<Role, std::io::Error, TransportAdapterAsyncRW>::into_transport(
            tokio::io::split(self),
        )
    }
}

pub type TransportWriter<Role, W> = FramedWrite<W, JsonRpcMessageCodec<TxJsonRpcMessage<Role>>>;

/// Default cap on the size of a single incoming line (one JSON-RPC message) for
/// [`AsyncRwTransport`].
///
/// Without a cap, a peer that never sends a newline makes the read buffer grow
/// until the process runs out of memory. 16 MiB matches the streamable HTTP
/// client's `DEFAULT_MAX_SSE_EVENT_SIZE`, so a payload that is acceptable over
/// HTTP is also acceptable over stdio.
pub const DEFAULT_MAX_LINE_LENGTH: usize = 16 * 1024 * 1024;

/// Largest read or write buffer kept between messages. A larger message gets a
/// buffer of its own size, which is released once the message is done, so one
/// large message does not hold its memory until the transport closes.
const MAX_RETAINED_BUFFER_CAPACITY: usize = 64 * 1024;

/// Maximum prefix retained while draining an oversized line. A small prefix is
/// enough to recover the conventional early `id` and `method` fields without
/// undermining the line-length bound.
const OVERSIZED_LINE_PREFIX_LENGTH: usize = 8 * 1024;

/// Maximum bytes buffered for a top-level `id` in [`EnvelopeScanner`].
const MAX_SCANNED_ID_BYTES: usize = 256;

/// Maximum bytes buffered for a top-level JSON key (including quotes and
/// escapes) in [`EnvelopeScanner`].
const MAX_SCANNED_KEY_BYTES: usize = 64;

pub struct AsyncRwTransport<Role: ServiceRole, R: AsyncRead, W: AsyncWrite> {
    read: BufReader<R>,
    line_buf: Vec<u8>,
    max_line_length: usize,
    /// Set once an oversized line has been rejected, until its terminating
    /// newline is seen. Lives on the struct rather than in `read_line` because
    /// `receive` is polled inside a `select!` and can be cancelled mid-discard.
    discarding: bool,
    /// Bounded prefix of the oversized line currently being discarded. This
    /// also lives across cancelled `receive` calls so a correlatable request
    /// can still receive an Invalid Request response after the line is drained.
    oversized_line_prefix: Vec<u8>,
    /// O(1)-memory scanner that tracks a top-level response `id` across the
    /// discarded tail when `result`/`error` precedes `id`.
    oversized_response_scanner: EnvelopeScanner,
    write: Arc<Mutex<Option<TransportWriter<Role, W>>>>,
    pending_error_response: Option<PendingErrorResponse>,
    _role: PhantomData<fn() -> Role>,
}

enum PendingErrorResponse {
    Queue(ErrorData, Option<RequestId>),
    Flush,
}

/// Outcome of a single bounded line read.
enum LineRead {
    /// A whole `\n`-terminated line is in `line_buf`.
    Line,
    /// The line exceeded `max_line_length`; it has been dropped.
    Oversized(Option<RejectedMessage>),
    /// The peer closed the stream.
    Eof,
    Io(std::io::Error),
}

/// Correlatable identity recovered from a line that cannot be delivered, because
/// it is oversized or does not parse.
#[derive(Debug, PartialEq, Eq)]
enum RejectedMessage {
    /// A request with a complete `id` and `method`; reply with an error.
    Request(RequestId),
    /// A response (`result` or `error`) with a complete `id`; surface an error to
    /// the local caller waiting on that `id` without writing back to the peer.
    Response(RequestId),
}

impl<Role: ServiceRole, R, W> AsyncRwTransport<Role, R, W>
where
    R: Send + AsyncRead + Unpin,
    W: Send + AsyncWrite + Unpin + 'static,
{
    pub fn new(read: R, write: W) -> Self {
        let read = BufReader::new(read);
        let write = Arc::new(Mutex::new(Some(FramedWrite::new(
            write,
            JsonRpcMessageCodec::<TxJsonRpcMessage<Role>>::default(),
        ))));
        Self {
            read,
            line_buf: Vec::new(),
            max_line_length: DEFAULT_MAX_LINE_LENGTH,
            discarding: false,
            oversized_line_prefix: Vec::new(),
            oversized_response_scanner: EnvelopeScanner::default(),
            write,
            pending_error_response: None,
            _role: PhantomData,
        }
    }

    /// Override the maximum size of a single incoming line.
    ///
    /// Defaults to [`DEFAULT_MAX_LINE_LENGTH`]. Lines are logged as soon as they
    /// exceed this limit and the rest of the line is discarded without buffering.
    /// The connection stays open.
    /// `usize::MAX` restores the previous unbounded behaviour. Must be greater
    /// than zero: with `0` every line is dropped.
    pub fn with_max_line_length(mut self, max_line_length: usize) -> Self {
        debug_assert!(
            max_line_length > 0,
            "max_line_length must be greater than zero"
        );
        self.max_line_length = max_line_length;
        self
    }

    /// Read one `\n`-terminated line into `self.line_buf` without ever letting
    /// it grow past `self.max_line_length`.
    ///
    /// This replaces `read_until`, which cannot be bounded: it does not return
    /// until it reaches a delimiter or EOF, so by the time its length could be
    /// inspected the memory has already been committed. Reading through
    /// `fill_buf`/`consume` lets the limit be checked before each append.
    ///
    /// Cancellation safety is preserved. `fill_buf` consumes nothing if the
    /// future is dropped, and the copy into `line_buf` and the matching
    /// `consume` are synchronous with no await between them, so a cancelled
    /// read leaves a partial line in `line_buf` for the next call to resume,
    /// exactly as `read_until` did.
    async fn read_line(&mut self) -> LineRead {
        loop {
            // The borrow of `self.read` taken by `fill_buf` has to end before
            // `consume` can be called, so the decision is made in this block
            // and applied after it.
            let (consumed, step) = {
                let available = match self.read.fill_buf().await {
                    Ok(available) => available,
                    Err(e) => return LineRead::Io(e),
                };
                if available.is_empty() {
                    return LineRead::Eof;
                }

                let newline = available.iter().position(|b| *b == b'\n');
                let take = newline.map_or(available.len(), |idx| idx + 1);

                if self.discarding {
                    // Still dropping the tail of a line already rejected.
                    self.oversized_response_scanner.feed(&available[..take]);
                    (
                        take,
                        newline.map(|_| Step::EndDiscard).unwrap_or(Step::More),
                    )
                } else if self.line_buf.len().saturating_add(take) > self.max_line_length {
                    tracing::error!(
                        max_line_length = self.max_line_length,
                        "Incoming message exceeded the maximum line length, discarding it"
                    );
                    let prefix_length = OVERSIZED_LINE_PREFIX_LENGTH.min(self.max_line_length);
                    self.oversized_line_prefix.clear();
                    self.oversized_line_prefix.extend_from_slice(
                        &self.line_buf[..self.line_buf.len().min(prefix_length)],
                    );
                    let remaining = prefix_length - self.oversized_line_prefix.len();
                    self.oversized_line_prefix
                        .extend_from_slice(&available[..take.min(remaining)]);
                    self.oversized_response_scanner = EnvelopeScanner::default();
                    self.oversized_response_scanner.feed(&self.line_buf);
                    self.oversized_response_scanner.feed(&available[..take]);
                    self.line_buf.clear();
                    self.line_buf.shrink_to(MAX_RETAINED_BUFFER_CAPACITY);
                    (
                        take,
                        if newline.is_some() {
                            // The oversized line ends here, nothing left to skip.
                            Step::Oversized
                        } else {
                            Step::OversizedNeedsDiscard
                        },
                    )
                } else {
                    self.line_buf.extend_from_slice(&available[..take]);
                    (
                        take,
                        if newline.is_some() {
                            Step::Line
                        } else {
                            Step::More
                        },
                    )
                }
            };
            self.read.consume(consumed);

            match step {
                Step::Line => return LineRead::Line,
                Step::More => {}
                Step::EndDiscard => {
                    self.discarding = false;
                    return LineRead::Oversized(self.finish_oversized_line());
                }
                Step::Oversized => {
                    return LineRead::Oversized(self.finish_oversized_line());
                }
                Step::OversizedNeedsDiscard => {
                    self.discarding = true;
                }
            }
        }
    }

    fn finish_oversized_line(&mut self) -> Option<RejectedMessage> {
        let message = oversized_message_from_prefix(&self.oversized_line_prefix);
        self.oversized_line_prefix.clear();
        let scanner = std::mem::take(&mut self.oversized_response_scanner);
        match message {
            Some(RejectedMessage::Request(id)) => Some(RejectedMessage::Request(id)),
            Some(RejectedMessage::Response(_)) | None => scanner
                .finish()
                .filter(|message| matches!(message, RejectedMessage::Response(_))),
        }
    }
}

/// Recover a correlatable request or response id from a truncated top-level JSON object.
///
/// Check all retained bytes before using an ID. An expected cutoff can follow
/// complete, delimited `id` and `method` (for requests) or `result`/`error`
/// (for responses) fields. Definite syntax errors, duplicate fields, and
/// messages mixing request and response fields keep the line unanswered.
fn oversized_message_from_prefix(prefix: &[u8]) -> Option<RejectedMessage> {
    let prefix = prefix.strip_prefix(UTF8_BOM.as_slice()).unwrap_or(prefix);
    // An incomplete final code point is consistent with a truncated prefix.
    if std::str::from_utf8(prefix).is_err_and(|error| error.error_len().is_some()) {
        return None;
    }

    let mut fields = OversizedPrefixFields::default();
    let mut deserializer = serde_json::Deserializer::from_slice(prefix);
    match deserializer
        .deserialize_map(&mut fields)
        .and_then(|()| deserializer.end())
    {
        Ok(()) => {}
        Err(error) if error.is_eof() => {
            // A final comma confirms the pending field even if the prefix ends
            // before the next key begins.
            // The parser has already consumed the closing quote of any pending string.
            if prefix.trim_ascii_end().ends_with(b",") {
                fields.confirm_pending_field();
            }
        }
        Err(_) => return None,
    }

    let id = fields.id?;
    if fields.has_method && !fields.has_response_field {
        Some(RejectedMessage::Request(id))
    } else if fields.has_response_field && !fields.has_method {
        Some(RejectedMessage::Response(id))
    } else {
        None
    }
}

#[derive(Default)]
struct OversizedPrefixFields {
    id: Option<RequestId>,
    has_method: bool,
    has_response_field: bool,
    pending: Option<OversizedPrefixField>,
}

enum OversizedPrefixField {
    Id(RequestId),
    Method,
}

impl OversizedPrefixFields {
    fn confirm_pending_field(&mut self) {
        match self.pending.take() {
            Some(OversizedPrefixField::Id(id)) => self.id = Some(id),
            Some(OversizedPrefixField::Method) => self.has_method = true,
            None => {}
        }
    }
}

impl<'de> Visitor<'de> for &mut OversizedPrefixFields {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON-RPC message object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key_seed(ConfirmFieldBeforeKey(self))? {
            match key.as_str() {
                "result" | "error" => {
                    if self.has_method {
                        return Err(A::Error::custom(
                            "JSON-RPC message cannot have both method and response fields",
                        ));
                    }
                    if self.has_response_field {
                        return Err(A::Error::custom(
                            "JSON-RPC response cannot have multiple result/error fields",
                        ));
                    }
                    self.has_response_field = true;
                    let _: serde_json::Value = map.next_value()?;
                }
                "id" if self.id.is_some() => return Err(A::Error::duplicate_field("id")),
                "method" if self.has_method => return Err(A::Error::duplicate_field("method")),
                "method" if self.has_response_field => {
                    return Err(A::Error::custom(
                        "JSON-RPC message cannot have both method and response fields",
                    ));
                }
                "id" => self.pending = Some(OversizedPrefixField::Id(map.next_value()?)),
                "method" => {
                    let _: String = map.next_value()?;
                    self.pending = Some(OversizedPrefixField::Method);
                }
                _ => {
                    // Validate string encoding and escapes even inside fields we do not use.
                    let _: serde_json::Value = map.next_value()?;
                }
            }
        }
        self.confirm_pending_field();
        Ok(())
    }
}

struct ConfirmFieldBeforeKey<'a>(&'a mut OversizedPrefixFields);

impl<'de> DeserializeSeed<'de> for ConfirmFieldBeforeKey<'_> {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        // A key after the first confirms the preceding comma. Without a
        // delimiter, a parsed number at EOF could still be part of a longer ID.
        self.0.confirm_pending_field();
        String::deserialize(deserializer)
    }
}

/// Reads the top-level `id` and message kind of a JSON-RPC object without
/// decoding the other values, so it works on lines `serde_json` rejects.
#[derive(Default)]
struct EnvelopeScanner {
    phase: ScannerPhase,
    depth: usize,
    in_string: bool,
    escape: bool,
    bom_matched: usize,
    key_buf: Vec<u8>,
    key_overflow: bool,
    id_buf: Vec<u8>,
    seen_id: bool,
    has_method: bool,
    has_response_field: bool,
    current_field: ScannerField,
    invalid: bool,
}

#[derive(Default, PartialEq, Eq)]
enum ScannerPhase {
    #[default]
    BeforeRoot,
    ExpectKeyOrEnd,
    Key,
    ExpectColon,
    Value,
    Closed,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum ScannerField {
    #[default]
    Other,
    Id,
}

impl EnvelopeScanner {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.invalid {
                return;
            }
            self.step(b);
        }
    }

    fn finish(self) -> Option<RejectedMessage> {
        if self.invalid || self.phase != ScannerPhase::Closed {
            return None;
        }
        let id = serde_json::from_slice(self.id_buf.trim_ascii()).ok()?;
        if self.has_method {
            Some(RejectedMessage::Request(id))
        } else if self.has_response_field {
            Some(RejectedMessage::Response(id))
        } else {
            None
        }
    }

    fn step(&mut self, b: u8) {
        if self.phase == ScannerPhase::BeforeRoot {
            if self.bom_matched < UTF8_BOM.len() && b == UTF8_BOM[self.bom_matched] {
                self.bom_matched += 1;
                return;
            }
            if self.bom_matched > 0 && self.bom_matched < UTF8_BOM.len() {
                self.invalid = true;
                return;
            }
            if b.is_ascii_whitespace() {
                return;
            }
            if b == b'{' {
                self.depth = 1;
                self.phase = ScannerPhase::ExpectKeyOrEnd;
            } else {
                self.invalid = true;
            }
            return;
        }

        if self.phase == ScannerPhase::Closed {
            if !b.is_ascii_whitespace() {
                self.invalid = true;
            }
            return;
        }

        if self.in_string {
            if self.phase == ScannerPhase::Value
                && self.depth == 1
                && self.current_field == ScannerField::Id
            {
                self.push_id_byte(b);
            } else if self.phase == ScannerPhase::Key && self.depth == 1 {
                if self.key_buf.len() < MAX_SCANNED_KEY_BYTES {
                    self.key_buf.push(b);
                } else {
                    self.key_overflow = true;
                }
            }

            if self.escape {
                self.escape = false;
            } else if b == b'\\' {
                self.escape = true;
            } else if b == b'"' {
                self.in_string = false;
                if self.phase == ScannerPhase::Key && self.depth == 1 {
                    self.finish_key();
                }
            }
            return;
        }

        match self.phase {
            ScannerPhase::ExpectKeyOrEnd => {
                if b.is_ascii_whitespace() {
                    return;
                }
                match b {
                    b'"' => {
                        self.in_string = true;
                        self.key_buf.clear();
                        self.key_buf.push(b'"');
                        self.key_overflow = false;
                        self.phase = ScannerPhase::Key;
                    }
                    b'}' => {
                        self.depth = 0;
                        self.phase = ScannerPhase::Closed;
                    }
                    _ => self.invalid = true,
                }
            }
            ScannerPhase::ExpectColon => {
                if b.is_ascii_whitespace() {
                    return;
                }
                if b == b':' {
                    self.phase = ScannerPhase::Value;
                } else {
                    self.invalid = true;
                }
            }
            ScannerPhase::Value => {
                if self.depth == 1 {
                    match b {
                        b'"' => {
                            self.in_string = true;
                            if self.current_field == ScannerField::Id {
                                self.push_id_byte(b);
                            }
                        }
                        b'{' | b'[' => {
                            if self.current_field == ScannerField::Id {
                                self.invalid = true;
                            } else {
                                self.depth += 1;
                            }
                        }
                        b',' => {
                            if self.current_field == ScannerField::Id
                                && self.id_buf.trim_ascii().is_empty()
                            {
                                self.invalid = true;
                            } else {
                                self.current_field = ScannerField::Other;
                                self.phase = ScannerPhase::ExpectKeyOrEnd;
                            }
                        }
                        b'}' => {
                            if self.current_field == ScannerField::Id
                                && self.id_buf.trim_ascii().is_empty()
                            {
                                self.invalid = true;
                            } else {
                                self.depth = 0;
                                self.current_field = ScannerField::Other;
                                self.phase = ScannerPhase::Closed;
                            }
                        }
                        _ => {
                            if self.current_field == ScannerField::Id {
                                self.push_id_byte(b);
                            }
                        }
                    }
                } else {
                    match b {
                        b'"' => self.in_string = true,
                        b'{' | b'[' => self.depth += 1,
                        b'}' | b']' => self.depth -= 1,
                        _ => {}
                    }
                }
            }
            ScannerPhase::BeforeRoot | ScannerPhase::Key | ScannerPhase::Closed => {}
        }
    }

    fn finish_key(&mut self) {
        if self.key_overflow {
            self.current_field = ScannerField::Other;
            self.phase = ScannerPhase::ExpectColon;
            return;
        }
        let Ok(key) = serde_json::from_slice::<String>(&self.key_buf) else {
            self.invalid = true;
            return;
        };
        match key.as_str() {
            "id" => {
                if self.seen_id {
                    self.invalid = true;
                    return;
                }
                self.seen_id = true;
                self.current_field = ScannerField::Id;
            }
            "method" => {
                if self.has_method || self.has_response_field {
                    self.invalid = true;
                    return;
                }
                self.has_method = true;
                self.current_field = ScannerField::Other;
            }
            "result" | "error" => {
                if self.has_method || self.has_response_field {
                    self.invalid = true;
                    return;
                }
                self.has_response_field = true;
                self.current_field = ScannerField::Other;
            }
            _ => {
                self.current_field = ScannerField::Other;
            }
        }
        self.phase = ScannerPhase::ExpectColon;
    }

    fn push_id_byte(&mut self, b: u8) {
        if self.id_buf.len() < MAX_SCANNED_ID_BYTES {
            self.id_buf.push(b);
        } else {
            self.invalid = true;
        }
    }
}

/// What to do once the `fill_buf` borrow has been released.
enum Step {
    Line,
    More,
    EndDiscard,
    Oversized,
    OversizedNeedsDiscard,
}

#[cfg(feature = "client")]
impl<R, W> AsyncRwTransport<crate::RoleClient, R, W>
where
    R: Send + AsyncRead + Unpin,
    W: Send + AsyncWrite + Unpin + 'static,
{
    pub fn new_client(read: R, write: W) -> Self {
        Self::new(read, write)
    }
}

#[cfg(feature = "server")]
impl<R, W> AsyncRwTransport<crate::RoleServer, R, W>
where
    R: Send + AsyncRead + Unpin,
    W: Send + AsyncWrite + Unpin + 'static,
{
    pub fn new_server(read: R, write: W) -> Self {
        Self::new(read, write)
    }
}

impl<Role: ServiceRole, R, W> Transport<Role> for AsyncRwTransport<Role, R, W>
where
    R: Send + AsyncRead + Unpin,
    W: Send + AsyncWrite + Unpin + 'static,
{
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<Role>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let lock = self.write.clone();
        async move {
            let mut write = lock.lock().await;
            if let Some(ref mut write) = *write {
                write.feed(item).await?;
                // Read before the flush: it advances the buffer, which lowers `capacity()`.
                let oversized = write.write_buffer().capacity() > MAX_RETAINED_BUFFER_CAPACITY;
                write.flush().await?;
                // Replaced only after a completed flush, when the buffer holds no unsent bytes.
                if oversized {
                    *write.write_buffer_mut() = BytesMut::new();
                }
                Ok(())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "Transport is closed",
                ))
            }
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<Role>> {
        loop {
            if let Some(state) = self.pending_error_response.as_mut() {
                let mut write = self.write.lock().await;
                let framed = write.as_mut()?;
                if let PendingErrorResponse::Queue(error, id) = state {
                    let response = TxJsonRpcMessage::<Role>::error(error.clone(), id.clone());
                    if framed.feed(response).await.is_err() {
                        return None;
                    }
                    *state = PendingErrorResponse::Flush;
                }
                if framed.flush().await.is_err() {
                    return None;
                }
                self.pending_error_response = None;
            }
            // `receive` is polled inside a `select!` in the service loop, so an
            // in-progress line read is dropped whenever another branch (e.g. an
            // outgoing response) becomes ready. `read_line` appends into
            // `self.line_buf` and only reports a line once it hits a delimiter,
            // so a cancelled read leaves its partial bytes there and the next
            // call resumes the same line; the buffer is cleared only after a
            // whole line has been consumed. Clearing at the top of the loop (the
            // behaviour before #947) discarded the partial read and so dropped
            // incoming requests under concurrent response load.
            match self.read_line().await {
                LineRead::Line => {}
                LineRead::Oversized(Some(RejectedMessage::Request(id))) => {
                    self.pending_error_response = Some(PendingErrorResponse::Queue(
                        ErrorData::invalid_request("Invalid request", None),
                        Some(id),
                    ));
                    continue;
                }
                LineRead::Oversized(Some(RejectedMessage::Response(id))) => {
                    return Some(RxJsonRpcMessage::<Role>::error(
                        ErrorData::oversized_message(self.max_line_length),
                        Some(id),
                    ));
                }
                LineRead::Oversized(None) => {
                    continue;
                }
                // EOF. Any bytes still in `line_buf` are an incomplete trailing
                // message with no delimiter, so there is nothing to deliver.
                LineRead::Eof => return None,
                LineRead::Io(e) => {
                    tracing::error!("Error reading from stream: {}", e);
                    return None;
                }
            }
            // A returned `read_line` means a full line is buffered. Parse it
            // (borrowing `line_buf`), then clear the buffer, keeping up to
            // `MAX_RETAINED_BUFFER_CAPACITY` for the next read, before handling
            // the parse result.
            let (parsed, rejected) = {
                let line = without_carriage_return(
                    self.line_buf.strip_suffix(b"\n").unwrap_or(&self.line_buf),
                );
                if line.is_empty() {
                    self.line_buf.clear();
                    continue;
                }
                let parsed =
                    try_parse_with_compatibility::<RxJsonRpcMessage<Role>>(line, "receive");
                let rejected = match &parsed {
                    Err(JsonRpcMessageCodecError::Serde(e)) if e.is_syntax() || e.is_eof() => {
                        let mut scanner = EnvelopeScanner::default();
                        scanner.feed(line);
                        scanner.finish()
                    }
                    _ => None,
                };
                (parsed, rejected)
            };
            self.line_buf.clear();
            self.line_buf.shrink_to(MAX_RETAINED_BUFFER_CAPACITY);
            match parsed {
                Ok(Some(msg)) => return Some(msg),
                Ok(None) => continue,
                Err(JsonRpcMessageCodecError::Serde(e)) => {
                    match e.classify() {
                        serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
                            let error = ErrorData::parse_error(format!("Parse error: {e}"), None);
                            match rejected {
                                Some(RejectedMessage::Request(id)) => {
                                    tracing::debug!("Rejecting unparsable request {id}: {e}");
                                    self.pending_error_response =
                                        Some(PendingErrorResponse::Queue(error, Some(id)));
                                }
                                Some(RejectedMessage::Response(id)) => {
                                    tracing::debug!(
                                        "Failing request {id}, unparsable response: {e}"
                                    );
                                    return Some(RxJsonRpcMessage::<Role>::error(error, Some(id)));
                                }
                                // Without an id there is nothing to correlate a reply to, and
                                // replying to invalid data can trigger an error storm if the peer
                                // echoes it back as more invalid data.
                                // See https://github.com/modelcontextprotocol/rust-sdk/issues/938
                                None => {
                                    tracing::debug!("Ignoring unparsable incoming message: {e}");
                                }
                            }
                        }
                        serde_json::error::Category::Data | serde_json::error::Category::Io => {
                            // Well-formed JSON that doesn't match the expected message shape is a
                            // real protocol error rather than unparsable input, so surface it with
                            // an Invalid Request response instead of silently dropping it.
                            tracing::debug!("Protocol error on incoming message: {e}");
                            self.pending_error_response = Some(PendingErrorResponse::Queue(
                                ErrorData::invalid_request("Invalid request", None),
                                None,
                            ));
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Error reading from stream: {}", e);
                    return None;
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        let mut write = self.write.lock().await;
        // A send whose future was dropped during its flush (the service loop abandons the progress
        // write of a request the peer cancelled) leaves the rest of its frame buffered, in the
        // codec or in the writer below it. Flush it before closing, so that the peer gets the
        // whole line. This is best effort: bounded by CLOSE_FLUSH_TIMEOUT, so that a peer that
        // stopped reading cannot hold the shutdown, and a write error or the timeout still leaves
        // the line partial.
        if let Some(mut framed) = write.take() {
            // Result unused: the writer is taken and dropped here, so nothing polls it again.
            let _ = super::flush_before_close::<TxJsonRpcMessage<Role>, _>(&mut framed).await;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct JsonRpcMessageCodec<T> {
    _marker: PhantomData<fn() -> T>,
    next_index: usize,
    max_length: usize,
    is_discarding: bool,
}

impl<T> Default for JsonRpcMessageCodec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> JsonRpcMessageCodec<T> {
    pub fn new() -> Self {
        Self {
            _marker: PhantomData,
            next_index: 0,
            max_length: usize::MAX,
            is_discarding: false,
        }
    }

    pub fn new_with_max_length(max_length: usize) -> Self {
        Self {
            max_length,
            ..Self::new()
        }
    }

    pub fn max_length(&self) -> usize {
        self.max_length
    }
}

fn without_carriage_return(s: &[u8]) -> &[u8] {
    s.strip_suffix(b"\r").unwrap_or(s)
}

/// UTF-8 byte order mark. RFC 8259 §8.1 allows JSON parsers to ignore a leading BOM.
const UTF8_BOM: &[u8; 3] = b"\xEF\xBB\xBF";

/// Check if a method is a standard MCP method (request, response, or notification).
/// This includes both requests and notifications defined in the MCP specification.
///
/// Based on MCP specification 2026-07-28: https://modelcontextprotocol.io/specification/2026-07-28
fn is_standard_method(method: &str) -> bool {
    matches!(
        method,
        "initialize"
            | "ping"
            | "server/discover"
            | "prompts/get"
            | "prompts/list"
            | "resources/list"
            | "resources/read"
            | "resources/subscribe"
            | "resources/unsubscribe"
            | "resources/templates/list"
            | "subscriptions/listen"
            | "tools/call"
            | "tools/list"
            | "completion/complete"
            | "elicitation/create"
            | "logging/setLevel"
            | "roots/list"
            | "sampling/createMessage"
    ) || is_standard_notification(method)
}

fn is_standard_notification(method: &str) -> bool {
    matches!(
        method,
        "notifications/cancelled"
            | "notifications/initialized"
            | "notifications/message"
            | "notifications/progress"
            | "notifications/prompts/list_changed"
            | "notifications/resources/list_changed"
            | "notifications/resources/updated"
            | "notifications/roots/list_changed"
            | "notifications/subscriptions/acknowledged"
            | "notifications/tools/list_changed"
    )
}

/// Determines if a notification should be ignored for compatibility.
fn should_ignore_notification(json_value: &serde_json::Value, method: &str) -> bool {
    let is_notification = json_value.get("id").is_none();

    // Ignore non-MCP notifications (like LSP messages) for compatibility
    if is_notification && !is_standard_method(method) {
        tracing::trace!(
            "Ignoring non-MCP notification '{}' for compatibility",
            method
        );
        return true;
    }

    // Ignore non-standard MCP notifications
    matches!(
        (
            method.starts_with("notifications/"),
            is_standard_notification(method)
        ),
        (true, false)
    )
}

/// Try to parse a message with compatibility handling for non-standard notifications
fn try_parse_with_compatibility<T: serde::de::DeserializeOwned>(
    line: &[u8],
    context: &str,
) -> Result<Option<T>, JsonRpcMessageCodecError> {
    let line = line.strip_prefix(UTF8_BOM.as_slice()).unwrap_or(line);
    if let Ok(line_str) = std::str::from_utf8(line) {
        match serde_json::from_slice(line) {
            Ok(item) => Ok(Some(item)),
            Err(e) => {
                if let Ok(json_value) = serde_json::from_str::<serde_json::Value>(line_str)
                    && let Some(method) =
                        json_value.get("method").and_then(serde_json::Value::as_str)
                {
                    // Check if this is a notification that should be ignored for compatibility
                    if should_ignore_notification(&json_value, method) {
                        return Ok(None);
                    }
                    // An error here would make the transport reply, which MCP forbids for
                    // notifications.
                    if json_value.get("id").is_none() && is_standard_notification(method) {
                        tracing::debug!("Ignoring malformed notification '{method}': {e}");
                        return Ok(None);
                    }
                }

                tracing::debug!(
                    "Failed to parse message {}: {} | Error: {}",
                    context,
                    line_str,
                    e
                );
                Err(JsonRpcMessageCodecError::Serde(e))
            }
        }
    } else {
        serde_json::from_slice(line)
            .map(Some)
            .map_err(JsonRpcMessageCodecError::Serde)
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum JsonRpcMessageCodecError {
    #[error("max line length exceeded")]
    MaxLineLengthExceeded,
    #[error("serde error {0}")]
    Serde(#[from] serde_json::Error),
    #[error("io error {0}")]
    Io(#[from] std::io::Error),
}

impl From<JsonRpcMessageCodecError> for std::io::Error {
    fn from(value: JsonRpcMessageCodecError) -> Self {
        match value {
            JsonRpcMessageCodecError::MaxLineLengthExceeded => {
                std::io::Error::new(std::io::ErrorKind::InvalidData, value)
            }
            JsonRpcMessageCodecError::Serde(e) => e.into(),
            JsonRpcMessageCodecError::Io(e) => e,
        }
    }
}

impl<T: DeserializeOwned> Decoder for JsonRpcMessageCodec<T> {
    type Item = T;

    type Error = JsonRpcMessageCodecError;

    fn decode(
        &mut self,
        buf: &mut BytesMut,
    ) -> Result<Option<Self::Item>, JsonRpcMessageCodecError> {
        loop {
            // Determine how far into the buffer we'll search for a newline. If
            // there's no max_length set, we'll read to the end of the buffer.
            let read_to = std::cmp::min(self.max_length.saturating_add(1), buf.len());

            let newline_offset = buf[self.next_index..read_to]
                .iter()
                .position(|b| *b == b'\n');

            match (self.is_discarding, newline_offset) {
                (true, Some(offset)) => {
                    // If we found a newline, discard up to that offset and
                    // then stop discarding. On the next iteration, we'll try
                    // to read a line normally.
                    buf.advance(offset + self.next_index + 1);
                    self.is_discarding = false;
                    self.next_index = 0;
                }
                (true, None) => {
                    // Otherwise, we didn't find a newline, so we'll discard
                    // everything we read. On the next iteration, we'll continue
                    // discarding up to max_len bytes unless we find a newline.
                    buf.advance(read_to);
                    self.next_index = 0;
                    if buf.is_empty() {
                        return Ok(None);
                    }
                }
                (false, Some(offset)) => {
                    // Found a line!
                    let newline_index = offset + self.next_index;
                    self.next_index = 0;
                    let line = buf.split_to(newline_index + 1);
                    let line = &line[..line.len() - 1];
                    let line = without_carriage_return(line);
                    // A blank line carries no message; skip it, as the stdio
                    // transport's own reader does, instead of failing to parse "".
                    if line.is_empty() {
                        continue;
                    }

                    // Use compatibility handling function
                    let item = match try_parse_with_compatibility(line, "decode")? {
                        Some(item) => item,
                        None => continue, // Skip non-standard message
                    };
                    return Ok(Some(item));
                }
                (false, None) if buf.len() > self.max_length => {
                    // Reached the maximum length without finding a
                    // newline, return an error and start discarding on the
                    // next call.
                    self.is_discarding = true;
                    return Err(JsonRpcMessageCodecError::MaxLineLengthExceeded);
                }
                (false, None) => {
                    // We didn't find a line or reach the length limit, so the next
                    // call will resume searching at the current offset.
                    self.next_index = read_to;
                    return Ok(None);
                }
            }
        }
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<T>, JsonRpcMessageCodecError> {
        Ok(match self.decode(buf)? {
            Some(frame) => Some(frame),
            None => {
                self.next_index = 0;
                // No terminating newline - return remaining data, if any
                if buf.is_empty() || buf == &b"\r"[..] {
                    None
                } else {
                    let line = buf.split_to(buf.len());
                    let line = without_carriage_return(&line);

                    // Use compatibility handling function
                    let item = match try_parse_with_compatibility(line, "decode_eof")? {
                        Some(item) => item,
                        None => return Ok(None), // Skip non-standard message
                    };
                    Some(item)
                }
            }
        })
    }
}

impl<T: Serialize> Encoder<T> for JsonRpcMessageCodec<T> {
    type Error = JsonRpcMessageCodecError;

    fn encode(&mut self, item: T, buf: &mut BytesMut) -> Result<(), JsonRpcMessageCodecError> {
        let start_len = buf.len();
        if let Err(err) = serde_json::to_writer(buf.writer(), &item) {
            buf.truncate(start_len);
            return Err(err.into());
        }
        buf.put_u8(b'\n');
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use futures::{Sink, Stream, StreamExt};
    use tokio_util::codec::FramedRead;

    use super::*;

    #[rstest::rstest]
    #[case::malformed_value(br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{"value":]}"#)]
    #[case::trailing_data(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}[]"#)]
    #[case::response_field(br#"{"jsonrpc":"2.0","id":1,"method":"ping","result":{}}"#)]
    #[case::both_result_and_error(
        br#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32603,"message":"x"}}"#
    )]
    #[case::duplicate_id(br#"{"jsonrpc":"2.0","id":1,"method":"ping","id":2}"#)]
    #[case::response_key_at_cutoff(br#"{"id":1,"method":"ping","error""#)]
    #[case::duplicate_method_at_cutoff(br#"{"id":1,"method":"ping","method""#)]
    #[case::id_without_delimiter(br#"{"method":"ping","id":1 "#)]
    #[case::method_without_delimiter(br#"{"id":1,"method":"ping""#)]
    #[case::response_id_without_delimiter(br#"{"result":{},"id":1 "#)]
    fn oversized_prefix_rejects_malformed_or_ambiguous_json(#[case] prefix: &[u8]) {
        assert_eq!(oversized_message_from_prefix(prefix), None);
    }

    #[rstest::rstest]
    #[case::id_before_partial_key(br#"{"method":"ping","id":1,"par"#)]
    #[case::method_before_partial_key(br#"{"id":1,"method":"ping","par"#)]
    #[case::comma_at_cutoff(br#"{"method":"ping","id":1,  "#)]
    #[case::closing_brace(br#"{"method":"ping","id":1}"#)]
    fn oversized_prefix_recovers_request_fields_with_confirmed_delimiters(#[case] prefix: &[u8]) {
        assert_eq!(
            oversized_message_from_prefix(prefix),
            Some(RejectedMessage::Request(RequestId::Number(1)))
        );
    }

    #[rstest::rstest]
    #[case::truncated_result_value(br#"{"jsonrpc":"2.0","id":1,"result":{"text":"xxxx"#)]
    #[case::truncated_error_value(
        br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"xxxx"#
    )]
    #[case::id_after_small_result(br#"{"jsonrpc":"2.0","result":{"ok":true},"id":1,"extra":"#)]
    #[case::closing_brace(br#"{"jsonrpc":"2.0","id":1,"result":{}}"#)]
    fn oversized_prefix_recovers_response_fields_with_confirmed_delimiters(#[case] prefix: &[u8]) {
        assert_eq!(
            oversized_message_from_prefix(prefix),
            Some(RejectedMessage::Response(RequestId::Number(1)))
        );
    }

    #[test]
    fn oversized_prefix_accepts_a_truncated_code_point_but_rejects_invalid_utf8() {
        let mut prefix = b"{\"id\":1,\"method\":\"ping\",\"params\":\"\xe2".to_vec();
        assert_eq!(
            oversized_message_from_prefix(&prefix),
            Some(RejectedMessage::Request(RequestId::Number(1)))
        );

        prefix.push(b'a');
        assert_eq!(oversized_message_from_prefix(&prefix), None);
    }

    fn from_async_read<T: DeserializeOwned, R: AsyncRead>(reader: R) -> impl Stream<Item = T> {
        FramedRead::new(reader, JsonRpcMessageCodec::<T>::default()).filter_map(|result| {
            if let Err(e) = &result {
                tracing::error!("Error reading from stream: {}", e);
            }
            futures::future::ready(result.ok())
        })
    }

    fn from_async_write<T: Serialize, W: AsyncWrite + Send>(
        writer: W,
    ) -> impl Sink<T, Error = std::io::Error> {
        FramedWrite::new(writer, JsonRpcMessageCodec::<T>::default()).sink_map_err(Into::into)
    }
    #[tokio::test]
    async fn test_decode() {
        use futures::StreamExt;
        use tokio::io::BufReader;

        let data = r#"{"jsonrpc":"2.0","method":"subtract","params":[42,23],"id":1}
    {"jsonrpc":"2.0","method":"subtract","params":[23,42],"id":2}
    {"jsonrpc":"2.0","method":"subtract","params":[42,23],"id":3}
    {"jsonrpc":"2.0","method":"subtract","params":[23,42],"id":4}
    {"jsonrpc":"2.0","method":"subtract","params":[42,23],"id":5}
    {"jsonrpc":"2.0","method":"subtract","params":[23,42],"id":6}
    {"jsonrpc":"2.0","method":"subtract","params":[42,23],"id":7}
    {"jsonrpc":"2.0","method":"subtract","params":[23,42],"id":8}
    {"jsonrpc":"2.0","method":"subtract","params":[42,23],"id":9}
    {"jsonrpc":"2.0","method":"subtract","params":[23,42],"id":10}

    "#;

        let mut cursor = BufReader::new(data.as_bytes());
        let mut stream = from_async_read::<serde_json::Value, _>(&mut cursor);

        for i in 1..=10 {
            let item = stream.next().await.unwrap();
            assert_eq!(
                item,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "subtract",
                    "params": if i % 2 != 0 { [42, 23] } else { [23, 42] },
                    "id": i,
                })
            );
        }
    }

    #[tokio::test]
    async fn test_encode() {
        let test_messages = vec![
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "subtract",
                "params": [42, 23],
                "id": 1,
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "subtract",
                "params": [23, 42],
                "id": 2,
            }),
        ];

        // Create a buffer to write to
        let mut buffer = Vec::new();
        let mut writer = from_async_write(&mut buffer);

        // Write the test messages
        for message in test_messages.iter() {
            writer.send(message.clone()).await.unwrap();
        }
        writer.close().await.unwrap();
        drop(writer);
        // Parse the buffer back into lines and check each one
        let output = String::from_utf8_lossy(&buffer);
        let mut lines = output.lines();

        for expected_message in test_messages {
            let line = lines.next().unwrap();
            let parsed_message: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(parsed_message, expected_message);
        }

        // Make sure there are no extra lines
        assert!(lines.next().is_none());
    }

    #[test]
    fn test_standard_notification_check() {
        // Test that all standard notifications are recognized
        assert!(is_standard_notification("notifications/cancelled"));
        assert!(is_standard_notification("notifications/initialized"));
        assert!(is_standard_notification("notifications/progress"));
        assert!(is_standard_notification(
            "notifications/resources/list_changed"
        ));
        assert!(is_standard_notification("notifications/resources/updated"));
        assert!(is_standard_notification(
            "notifications/prompts/list_changed"
        ));
        assert!(is_standard_notification("notifications/tools/list_changed"));
        assert!(is_standard_notification("notifications/message"));
        assert!(is_standard_notification("notifications/roots/list_changed"));
        assert!(is_standard_notification(
            "notifications/subscriptions/acknowledged"
        ));

        // Test that non-standard notifications are not recognized
        assert!(!is_standard_notification("notifications/stderr"));
        assert!(!is_standard_notification("notifications/custom"));
        assert!(!is_standard_notification("notifications/debug"));
        assert!(!is_standard_notification("some/other/method"));
    }

    #[test]
    fn test_2026_07_28_standard_method_check() {
        for method in [
            "elicitation/create",
            "server/discover",
            "subscriptions/listen",
        ] {
            assert!(is_standard_method(method), "{method} should be standard");
        }
    }

    #[test]
    fn test_current_standard_notification_is_not_ignored() {
        let method = "notifications/subscriptions/acknowledged";
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
        });

        assert!(!should_ignore_notification(&notification, method));
    }

    #[test]
    fn test_unknown_notification_is_ignored() {
        let method = "notifications/custom";
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
        });

        assert!(should_ignore_notification(&notification, method));
    }

    #[test]
    fn decode_returns_the_message_after_an_ignored_line() {
        use crate::model::{ClientJsonRpcMessage, JsonRpcMessage};

        let mut codec = JsonRpcMessageCodec::<ClientJsonRpcMessage>::default();
        let mut buf = BytesMut::from(
            &b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/custom\",\"params\":[1]}\n\
               {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n"[..],
        );

        let message = codec.decode(&mut buf).unwrap();

        assert!(matches!(message, Some(JsonRpcMessage::Request(_))));
        assert!(buf.is_empty());
    }

    #[test]
    fn decode_skips_blank_lines_between_messages() {
        use crate::model::{ClientJsonRpcMessage, JsonRpcMessage};

        let mut codec = JsonRpcMessageCodec::<ClientJsonRpcMessage>::default();
        let mut buf =
            BytesMut::from(&b"\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\r\n"[..]);

        let message = codec.decode(&mut buf).unwrap();
        assert!(matches!(message, Some(JsonRpcMessage::Request(_))));
        assert!(codec.decode(&mut buf).unwrap().is_none());
        assert!(buf.is_empty());
    }

    #[test]
    fn decode_drains_only_ignored_lines() {
        use crate::model::ClientJsonRpcMessage;

        let mut codec = JsonRpcMessageCodec::<ClientJsonRpcMessage>::default();
        let mut buf = BytesMut::from(
            &b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/custom\",\"params\":[1]}\n\
               {\"jsonrpc\":\"2.0\",\"method\":\"notifications/custom\",\"params\":[2]}\n"[..],
        );

        let message = codec.decode(&mut buf).unwrap();

        assert!(message.is_none());
        assert!(buf.is_empty());
    }

    #[test]
    fn test_compatibility_function() {
        // Test the compatibility function directly
        let stderr_message =
            r#"{"method":"notifications/stderr","params":{"content":"stderr message"}}"#;
        let custom_message = r#"{"method":"notifications/custom","params":{"data":"custom"}}"#;
        let standard_message =
            r#"{"method":"notifications/message","params":{"level":"info","data":"standard"}}"#;
        let progress_message = r#"{"method":"notifications/progress","params":{"progressToken":"token","progress":50}}"#;

        // Test with valid JSON - all should parse successfully
        let result1 =
            try_parse_with_compatibility::<serde_json::Value>(stderr_message.as_bytes(), "test");
        let result2 =
            try_parse_with_compatibility::<serde_json::Value>(custom_message.as_bytes(), "test");
        let result3 =
            try_parse_with_compatibility::<serde_json::Value>(standard_message.as_bytes(), "test");
        let result4 =
            try_parse_with_compatibility::<serde_json::Value>(progress_message.as_bytes(), "test");

        // All should parse successfully since they're valid JSON
        assert!(result1.is_ok());
        assert!(result2.is_ok());
        assert!(result3.is_ok());
        assert!(result4.is_ok());

        // Standard notifications should return Some(value)
        assert!(result3.unwrap().is_some());
        assert!(result4.unwrap().is_some());

        println!("Standard notifications are preserved, non-standard are handled gracefully");
    }

    #[tokio::test]
    async fn test_decode_strips_utf8_bom() {
        use futures::StreamExt;
        use tokio::io::BufReader;

        // Valid JSON-RPC message preceded by a UTF-8 BOM (EF BB BF). Some Windows
        // tooling and editors prepend this; the codec should ignore it per RFC 8259 §8.1.
        let mut data = Vec::new();
        data.extend_from_slice(UTF8_BOM);
        data.extend_from_slice(br#"{"jsonrpc":"2.0","method":"ping","id":1}"#);
        data.push(b'\n');

        let mut cursor = BufReader::new(&data[..]);
        let mut stream = from_async_read::<serde_json::Value, _>(&mut cursor);

        let item = stream
            .next()
            .await
            .expect("should decode BOM-prefixed line");
        assert_eq!(
            item,
            serde_json::json!({"jsonrpc": "2.0", "method": "ping", "id": 1})
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn receive_ignores_parse_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::{RoleServer, transport::Transport};

        // Two paired streams: `server_io` is wrapped by the transport; the test
        // drives `client_io` to act as the peer.
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (server_r, server_w) = tokio::io::split(server_io);
        let (mut client_r, mut client_w) = tokio::io::split(client_io);

        let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(server_r, server_w);

        client_w
            .write_all(
                b"not json\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            )
            .await
            .unwrap();

        // The unparsable line is skipped and the next valid message is still yielded.
        let received = transport
            .receive()
            .await
            .expect("transport should skip the invalid line and yield the next valid message");
        assert_eq!(
            serde_json::to_value(&received).unwrap()["method"],
            "notifications/initialized",
        );

        // No response is sent back for the unparsable message (issue #938). Dropping the
        // transport closes its write side, so the peer reads to EOF and should see no bytes.
        drop(transport);
        let mut reply_buf = Vec::new();
        client_r.read_to_end(&mut reply_buf).await.unwrap();
        assert!(
            reply_buf.is_empty(),
            "expected no response to an unparsable message, got: {}",
            String::from_utf8_lossy(&reply_buf),
        );
    }

    #[cfg(feature = "server")]
    #[rstest::rstest]
    #[case::lone_surrogate(
        br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"\ud83d"}}"#
    )]
    #[case::id_after_params(
        br#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"\ud83d"},"id":7}"#
    )]
    #[case::invalid_utf8(
        b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"\xff\"}}"
    )]
    #[tokio::test]
    async fn receive_should_answer_unparsable_request_with_parse_error(#[case] line: &[u8]) {
        use tokio::io::AsyncReadExt;

        use crate::RoleServer;

        let input = [
            line,
            b"\n{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}\n",
        ]
        .concat();
        let (writer, mut peer) = tokio::io::duplex(4096);
        let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(&input[..], writer);

        let received = transport
            .receive()
            .await
            .expect("transport should answer the line and yield the next message");
        assert_eq!(serde_json::to_value(&received).unwrap()["id"], 8);

        drop(transport);
        let mut reply = Vec::new();
        peer.read_to_end(&mut reply).await.unwrap();
        let reply: serde_json::Value =
            serde_json::from_slice(&reply).expect("exactly one reply is written");
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], -32700);
    }

    #[cfg(feature = "client")]
    #[rstest::rstest]
    #[case::lone_surrogate(
        br#"{"result":{"content":[{"type":"text","text":"done \ud83d"}]},"jsonrpc":"2.0","id":7}"#
    )]
    #[case::error_message(
        br#"{"jsonrpc":"2.0","id":7,"error":{"code":-32603,"message":"\ud83d"}}"#
    )]
    #[case::invalid_utf8(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"text\":\"\xff\"}}")]
    #[tokio::test]
    async fn receive_should_fail_pending_request_on_unparsable_response(#[case] line: &[u8]) {
        use tokio::io::AsyncReadExt;

        use crate::RoleClient;

        let input = [line, b"\n"].concat();
        let (writer, mut peer) = tokio::io::duplex(4096);
        let mut transport = AsyncRwTransport::<RoleClient, _, _>::new(&input[..], writer);

        let received = transport
            .receive()
            .await
            .expect("transport should yield an error for the pending request");
        let received = serde_json::to_value(&received).unwrap();
        assert_eq!(received["id"], 7);
        assert_eq!(received["error"]["code"], -32700);

        drop(transport);
        let mut reply = Vec::new();
        peer.read_to_end(&mut reply).await.unwrap();
        assert!(reply.is_empty(), "a response must not be answered");
    }

    #[cfg(feature = "server")]
    #[rstest::rstest]
    #[case::notification(
        br#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"message":"\ud83d"}}"#
    )]
    #[case::unparsable_id(br#"{"jsonrpc":"2.0","id":"\ud83d","method":"ping"}"#)]
    #[case::duplicate_id(br#"{"jsonrpc":"2.0","id":7,"id":8,"method":"ping","params":"\ud83d"}"#)]
    #[case::duplicate_method(
        br#"{"jsonrpc":"2.0","id":7,"method":"ping","method":"ping","params":"\ud83d"}"#
    )]
    #[case::method_and_result(
        br#"{"jsonrpc":"2.0","id":7,"method":"ping","result":{"text":"\ud83d"}}"#
    )]
    #[case::neither_method_nor_result(br#"{"jsonrpc":"2.0","id":7,"text":"\ud83d"}"#)]
    #[case::truncated(br#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{"text":"#)]
    #[tokio::test]
    async fn receive_should_ignore_unparsable_line_without_usable_id(#[case] line: &[u8]) {
        use tokio::io::AsyncReadExt;

        use crate::RoleServer;

        let input = [line, b"\n"].concat();
        let (writer, mut peer) = tokio::io::duplex(4096);
        let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(&input[..], writer);

        assert!(transport.receive().await.is_none());

        drop(transport);
        let mut reply = String::new();
        peer.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, "");
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn receive_responds_to_protocol_error() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        use crate::{RoleServer, transport::Transport};

        let (server_io, client_io) = tokio::io::duplex(4096);
        let (server_r, server_w) = tokio::io::split(server_io);
        let (client_r, mut client_w) = tokio::io::split(client_io);

        let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(server_r, server_w);

        // Well-formed JSON that does not match the JSON-RPC message shape, followed by a
        // valid notification. Unlike unparsable bytes, this is a protocol error: the
        // transport should reply to it and still yield the next valid message.
        client_w
            .write_all(
                b"{\"foo\":\"bar\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            )
            .await
            .unwrap();

        let received = transport.receive().await.expect(
            "transport should reply to the protocol error and yield the next valid message",
        );
        assert_eq!(
            serde_json::to_value(&received).unwrap()["method"],
            "notifications/initialized",
        );

        // A protocol error gets an error response back (id omitted since it can't be read).
        let mut reply_buf = Vec::new();
        let mut peer = BufReader::new(client_r);
        peer.read_until(b'\n', &mut reply_buf).await.unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&reply_buf).unwrap();
        assert_eq!(
            reply,
            serde_json::json!({
                "jsonrpc": "2.0",
                "error": {"code": -32600, "message": "Invalid request"},
            }),
        );
    }

    #[cfg(feature = "server")]
    #[rstest::rstest]
    #[case::array_params(
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":[]}"#,
        ""
    )]
    #[case::number_params(
        r#"{"jsonrpc":"2.0","method":"notifications/progress","params":5}"#,
        ""
    )]
    #[case::request_without_id(
        r#"{"jsonrpc":"2.0","method":"tools/call","params":[]}"#,
        "{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32600,\"message\":\"Invalid request\"}}\n"
    )]
    #[tokio::test]
    async fn receive_does_not_reply_to_malformed_notification(
        #[case] line: &str,
        #[case] expected_reply: &str,
    ) {
        use tokio::io::AsyncReadExt;

        use crate::{RoleServer, transport::Transport};

        let input = format!("{line}\n{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}}\n");
        let (writer, mut peer) = tokio::io::duplex(4096);
        let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(input.as_bytes(), writer);

        let received = transport
            .receive()
            .await
            .expect("transport should skip the line and yield the next message");
        assert_eq!(serde_json::to_value(&received).unwrap()["id"], 1);

        drop(transport);
        let mut reply = String::new();
        peer.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, expected_reply);
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn protocol_error_reply_survives_cancellation_waiting_for_writer() {
        use tokio::io::AsyncReadExt;

        use crate::RoleServer;

        let input = b"{\"foo\":\"bar\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":1}\n";
        let (writer, mut peer) = tokio::io::duplex(4096);
        let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(&input[..], writer);
        let write = transport.write.clone();
        let guard = write.lock().await;
        {
            let mut receive = Box::pin(transport.receive());
            assert!(futures::poll!(&mut receive).is_pending());
        }
        drop(guard);

        let next = transport
            .receive()
            .await
            .expect("the next request survives");
        assert_eq!(serde_json::to_value(next).unwrap()["id"], 1);
        transport.close().await.unwrap();

        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes).await.unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&bytes)
            .expect("cancelling a writer-lock wait must not lose the protocol error reply");
        assert_eq!(
            reply,
            serde_json::json!({
                "jsonrpc": "2.0",
                "error": {"code": -32600, "message": "Invalid request"},
            }),
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn protocol_error_reply_survives_cancellation_during_flush() {
        use tokio::io::AsyncReadExt;

        use crate::RoleServer;

        let input = b"{\"foo\":\"bar\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":1}\n";
        // A single byte of capacity suspends flushing after only part of the reply.
        let (writer, mut peer) = tokio::io::duplex(1);
        let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(&input[..], writer);
        {
            let mut receive = Box::pin(transport.receive());
            assert!(futures::poll!(&mut receive).is_pending());
        }

        let output = tokio::spawn(async move {
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).await.unwrap();
            bytes
        });
        let next = transport
            .receive()
            .await
            .expect("the next request survives");
        assert_eq!(serde_json::to_value(next).unwrap()["id"], 1);
        transport.close().await.unwrap();

        let bytes = output.await.unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&bytes)
            .expect("cancelling a partial flush must preserve one complete protocol error reply");
        assert_eq!(
            reply,
            serde_json::json!({
                "jsonrpc": "2.0",
                "error": {"code": -32600, "message": "Invalid request"},
            }),
        );
    }
    #[cfg(feature = "server")]
    #[tokio::test]
    async fn receive_rejects_request_with_unusable_id() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        use crate::{RoleServer, transport::Transport};

        let (server_io, client_io) = tokio::io::duplex(4096);
        let (server_r, server_w) = tokio::io::split(server_io);
        let (client_r, mut client_w) = tokio::io::split(client_io);

        let mut transport = AsyncRwTransport::<RoleServer, _, _>::new(server_r, server_w);

        // A request whose `id` is not an integer or a string, followed by a valid
        // notification. The request must be answered with an error, not read as a
        // notification and dropped, or the peer waits for a response forever.
        client_w
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1.5,\"method\":\"tools/list\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            )
            .await
            .unwrap();

        let received = transport
            .receive()
            .await
            .expect("transport should reject the request and yield the next valid message");
        assert_eq!(
            serde_json::to_value(&received).unwrap()["method"],
            "notifications/initialized",
        );

        let mut reply_buf = Vec::new();
        let mut peer = BufReader::new(client_r);
        peer.read_until(b'\n', &mut reply_buf).await.unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&reply_buf).unwrap();
        assert_eq!(
            reply,
            serde_json::json!({
                "jsonrpc": "2.0",
                "error": {"code": -32600, "message": "Invalid request"},
            }),
        );
    }

    #[cfg(feature = "server")]
    fn text_reply(id: i64, text_len: usize) -> TxJsonRpcMessage<crate::RoleServer> {
        use crate::model::{CallToolResult, ContentBlock, ServerResult};

        let result = CallToolResult::success(vec![ContentBlock::text("x".repeat(text_len))]);
        TxJsonRpcMessage::<crate::RoleServer>::response(
            ServerResult::CallToolResult(result),
            RequestId::Number(id),
        )
    }

    #[cfg(feature = "server")]
    async fn write_buffer_capacity<R, W>(
        transport: &AsyncRwTransport<crate::RoleServer, R, W>,
    ) -> usize
    where
        R: AsyncRead,
        W: AsyncWrite,
    {
        let write = transport.write.lock().await;
        write
            .as_ref()
            .expect("transport is open")
            .write_buffer()
            .capacity()
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn send_should_release_write_buffer_after_large_message() {
        use crate::{RoleServer, transport::Transport};

        let mut transport =
            AsyncRwTransport::<RoleServer, _, _>::new(tokio::io::empty(), tokio::io::sink());
        transport.send(text_reply(1, 1024 * 1024)).await.unwrap();

        assert!(write_buffer_capacity(&transport).await <= MAX_RETAINED_BUFFER_CAPACITY);
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn send_should_keep_write_buffer_after_small_message() {
        use crate::{RoleServer, transport::Transport};

        let mut transport =
            AsyncRwTransport::<RoleServer, _, _>::new(tokio::io::empty(), tokio::io::sink());
        transport.send(text_reply(1, 100)).await.unwrap();

        assert!(write_buffer_capacity(&transport).await > 0);
    }

    #[cfg(feature = "server")]
    #[rstest::rstest]
    #[case::delivered_line(usize::MAX)]
    #[case::oversized_line(512 * 1024)]
    #[tokio::test]
    async fn receive_should_shrink_line_buffer_after_large_line(#[case] max_line_length: usize) {
        use crate::{RoleServer, transport::Transport};

        let input = format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/large\",\"params\":{{\"text\":\"{}\"}}}}\n",
            "x".repeat(1024 * 1024)
        );
        let mut transport =
            AsyncRwTransport::<RoleServer, _, _>::new(input.as_bytes(), tokio::io::sink())
                .with_max_line_length(max_line_length);
        while transport.receive().await.is_some() {}

        assert!(transport.line_buf.capacity() <= MAX_RETAINED_BUFFER_CAPACITY);
    }

    #[test]
    fn encode_error_does_not_leave_partial_frame_in_buffer() {
        use crate::model::{CustomNotification, JsonRpcNotification, ServerNotification};

        let mut codec = JsonRpcMessageCodec::<JsonRpcNotification<ServerNotification>>::default();
        let mut buf = BytesMut::new();

        let bad = JsonRpcNotification {
            jsonrpc: crate::model::JsonRpcVersion2_0,
            notification: ServerNotification::CustomNotification(CustomNotification::new(
                "notifications/bad",
                Some(serde_json::json!([1, 2, 3])),
            )),
        };
        assert!(codec.encode(bad, &mut buf).is_err());
        assert!(buf.is_empty());

        let good = JsonRpcNotification {
            jsonrpc: crate::model::JsonRpcVersion2_0,
            notification: ServerNotification::CustomNotification(CustomNotification::new(
                "notifications/good",
                Some(serde_json::json!({ "ok": true })),
            )),
        };
        codec.encode(good, &mut buf).unwrap();
        let line = std::str::from_utf8(&buf).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(parsed["method"], "notifications/good");
        assert_eq!(parsed["params"], serde_json::json!({ "ok": true }));
    }
}
