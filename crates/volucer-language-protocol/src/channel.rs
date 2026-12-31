//! The channel: the request/response exchange on top of the frame codec.
//!
//! [`LanguageChannel`] owns both directions of one runtime connection and implements the exchange
//! described in the crate docs. It is generic over `Read`/`Write` so the tests can drive it over a
//! `Cursor` — the same code path the host uses over a socket.
//!
//! Three decisions are worth stating because a reader would otherwise expect them to be different:
//!
//! - **`body_len` is authoritative _and_ the last body frame is flagged.** The length lets the
//!   runtime size its read before receiving a byte and lets a truncated body be detected instead
//!   of hanging; the flag is a cheap second check that catches a desynchronised stream.
//! - **Unsolicited frames are collected, never discarded.** A runtime's log line arriving in the
//!   middle of a response is normal, so the reader skips it or collects it rather than failing the
//!   request.
//! - **A streamed response needs no length.** A runtime that generates its body as it goes declares
//!   [`flags::STREAMED`] and ends the body at `END`, which becomes the only end signal.
//!
//! # Why the stream state lives on the channel
//!
//! A body is read through *this* connection, and the same connection serves the next request
//! afterwards. A returned handle that borrowed the channel would need a lifetime that outlives the
//! caller's borrow; a handle that owned a pointer to it would be unsound. Keeping `streaming` here
//! means only one thing can read the connection either way, and no call needs a borrow that
//! outlives the call.

use std::io::{BufReader, BufWriter, Read, Write};

use crate::error::{ProtocolError, Result};
use crate::header::{
    crc32c, flags, read_header, read_payload, write_frame, Checksum, Header, MessageType,
    MAX_BODY_CHUNK, PROTOCOL_VERSION,
};
use crate::message::{
    Control, ErrorReport, Hello, HelloAck, Json, LogRecord, MetricRecord, RequestEnd, RequestHead,
    ResponseHead,
};

/// The capacity of the channel's buffers.
///
/// Sized to hold a whole small request, a response head and an `END` frame. A larger buffer would
/// not remove a syscall, because a frame larger than it still takes several.
const BUFFER_CAPACITY: usize = 8 * 1024;

/// The request id a runtime uses for unsolicited frames.
pub const UNSOLICITED: u32 = 0;

/// The first request id the client allocates.
///
/// Starting at 1 rather than 0 keeps `0` unambiguously "not a request", which makes a stray
/// correlation bug visible instead of silently matching.
pub const FIRST_REQUEST_ID: u32 = 1;

/// What a buffered exchange produced.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerResponse {
    /// The response head.
    pub head: ResponseHead,
    /// The response body.
    pub body: Vec<u8>,
    /// The runtime's terminal accounting.
    pub end: RequestEnd,
    /// Log lines the runtime emitted during the request.
    pub logs: Vec<LogRecord>,
    /// Metric samples the runtime emitted during the request.
    pub metrics: Vec<MetricRecord>,
}

/// The opening of an exchange.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamedResponse {
    /// The runtime answered with a whole body.
    Buffered(WorkerResponse),
    /// The runtime is streaming its body. Read it with [`LanguageChannel::next_chunk`].
    Streamed(ResponseHead),
}

/// One piece of a streamed body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamChunk {
    /// Body bytes; more follow.
    Chunk(Vec<u8>),
    /// The body is complete, with the runtime's terminal accounting.
    Last {
        /// The runtime's terminal accounting.
        end: RequestEnd,
    },
}

/// One runtime connection, buffered in both directions.
///
/// A `LanguageChannel` is **half-duplex by construction**: a runtime answers only after a request's
/// body is complete, so a frame left in a buffer would be a deadlock rather than a latency win.
/// Every message that ends a logical step therefore flushes.
pub struct LanguageChannel<R: Read, W: Write> {
    reader: BufReader<R>,
    writer: BufWriter<W>,
    next_request_id: u32,
    checksum: Checksum,
    handshaken: bool,
    /// The request whose streamed body is being read, if one is.
    streaming: Option<u32>,
}

impl<R: Read, W: Write> std::fmt::Debug for LanguageChannel<R, W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanguageChannel")
            .field("next_request_id", &self.next_request_id)
            .field("checksum", &self.checksum)
            .field("handshaken", &self.handshaken)
            .field("streaming", &self.streaming)
            .finish_non_exhaustive()
    }
}

impl<R: Read, W: Write> LanguageChannel<R, W> {
    /// Wrap a connected runtime's two halves, buffered.
    ///
    /// The checksum policy starts [`Checksum::Required`] and is settled by
    /// [`Self::handshake`]. A channel that is never handshaken stays strict, which is the safe
    /// direction: this end never sends frames a runtime did not say it would accept unchecked.
    pub fn new(reader: R, writer: W) -> Self {
        LanguageChannel {
            reader: BufReader::with_capacity(BUFFER_CAPACITY, reader),
            writer: BufWriter::with_capacity(BUFFER_CAPACITY, writer),
            next_request_id: FIRST_REQUEST_ID,
            checksum: Checksum::Required,
            handshaken: false,
            streaming: None,
        }
    }

    /// The checksum policy the handshake settled on.
    #[must_use]
    pub fn checksum(&self) -> Checksum {
        self.checksum
    }

    /// The request id that will be used next.
    #[must_use]
    pub fn next_request_id(&self) -> u32 {
        self.next_request_id
    }

    /// Whether a streamed body is still being read.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.streaming.is_some()
    }

    /// Send `HELLO` and require a matching `HELLO_ACK`.
    ///
    /// The handshake is the only exchange in which a mismatched protocol version is a refusal
    /// rather than a decoding failure: it is the point at which both ends state what they speak.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::HandshakeAborted`] when the runtime answers with anything but
    /// `HELLO_ACK`, and any framing or decoding failure.
    pub fn handshake(&mut self, hello: &Hello) -> Result<HelloAck> {
        let payload = hello.encode()?;
        self.send_json(MessageType::Hello, UNSOLICITED, &payload)?;

        let (header, payload) = self.read_message()?;
        if header.message_type != MessageType::HelloAck {
            return Err(ProtocolError::HandshakeAborted {
                actual: header.message_type,
            });
        }

        let ack = HelloAck::decode(&payload)?;
        if ack.protocol_version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion {
                found: ack.protocol_version,
                expected: PROTOCOL_VERSION,
            });
        }

        self.checksum = Checksum::from_handshake(hello.no_checksum, ack.no_checksum);
        self.handshaken = true;
        Ok(ack)
    }

    /// Serve one request and read its whole buffered response.
    ///
    /// # Errors
    ///
    /// A framing failure, or [`ProtocolError::Remote`] when the runtime reports one request's
    /// failure without breaking the stream.
    pub fn request(&mut self, head: &RequestHead, body: &[u8]) -> Result<WorkerResponse> {
        self.require_idle()?;
        let request_id = self.send_request(head, body)?;

        let mut response = WorkerResponse {
            head: ResponseHead {
                status: 200,
                headers: Vec::new(),
                body_len: Some(0),
            },
            body: Vec::new(),
            end: RequestEnd::default(),
            logs: Vec::new(),
            metrics: Vec::new(),
        };
        let mut have_head = false;

        loop {
            let (header, payload) = self.read_frame()?;
            match header.message_type {
                MessageType::Response => {
                    self.check_request_id(request_id, header.request_id)?;
                    response.head = ResponseHead::decode(&payload)?;
                    have_head = true;
                }
                MessageType::Body => {
                    self.check_request_id(request_id, header.request_id)?;
                    if !have_head {
                        return Err(ProtocolError::Remote {
                            message: format!("request {request_id} sent a body before its head"),
                        });
                    }
                    response.body.extend_from_slice(&payload);
                }
                MessageType::End => {
                    self.check_request_id(request_id, header.request_id)?;
                    if !have_head {
                        return Err(ProtocolError::Remote {
                            message: format!("request {request_id} ended before its response head"),
                        });
                    }
                    response.end = RequestEnd::decode(&payload)?;
                    check_declared_length(&response.head, response.body.len())?;
                    return Ok(response);
                }
                MessageType::Log => response.logs.push(LogRecord::decode(&payload)?),
                MessageType::Metric => response.metrics.push(MetricRecord::decode(&payload)?),
                MessageType::Error => {
                    let error = ErrorReport::decode(&payload)?;
                    return Err(ProtocolError::Remote {
                        message: error.message,
                    });
                }
                other => return Err(ProtocolError::UnexpectedFrame { actual: other }),
            }
        }
    }

    /// Serve one request and hand back its opening.
    ///
    /// The runtime decides whether to stream. When it does, this returns
    /// [`StreamedResponse::Streamed`] and the caller reads [`Self::next_chunk`] until it reports
    /// [`StreamChunk::Last`]. When it does not, this returns the whole answer, so a caller that
    /// wanted streaming but received a buffered response needs no second code path.
    ///
    /// # Errors
    ///
    /// A framing failure, or [`ProtocolError::Remote`].
    pub fn request_streaming(
        &mut self,
        head: &RequestHead,
        body: &[u8],
    ) -> Result<StreamedResponse> {
        self.require_idle()?;
        let request_id = self.send_request(head, body)?;

        let mut logs = Vec::new();
        let mut metrics = Vec::new();
        loop {
            let (header, payload) = self.read_frame()?;
            match header.message_type {
                MessageType::Response => {
                    self.check_request_id(request_id, header.request_id)?;
                    let response_head = ResponseHead::decode(&payload)?;
                    if header.flags & flags::STREAMED == 0 {
                        let body = self.collect_body(request_id)?;
                        logs.extend(body.logs);
                        metrics.extend(body.metrics);
                        check_declared_length(&response_head, body.body.len())?;
                        return Ok(StreamedResponse::Buffered(WorkerResponse {
                            head: response_head,
                            body: body.body,
                            end: body.end,
                            logs,
                            metrics,
                        }));
                    }
                    self.streaming = Some(request_id);
                    return Ok(StreamedResponse::Streamed(response_head));
                }
                MessageType::Log => logs.push(LogRecord::decode(&payload)?),
                MessageType::Metric => metrics.push(MetricRecord::decode(&payload)?),
                MessageType::Error => {
                    let error = ErrorReport::decode(&payload)?;
                    return Err(ProtocolError::Remote {
                        message: error.message,
                    });
                }
                other => return Err(ProtocolError::UnexpectedFrame { actual: other }),
            }
        }
    }

    /// Read the next piece of the streamed body opened by [`Self::request_streaming`].
    ///
    /// Returns [`StreamChunk::Last`] once and clears the streaming state, leaving the connection
    /// ready for the next request. Calling it with no stream open is a protocol error rather than a
    /// panic: the caller may be a pool that reused the connection after a failure.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::NotStreaming`] when no stream is open, or any framing failure.
    pub fn next_chunk(&mut self) -> Result<StreamChunk> {
        let request_id = self.streaming.ok_or(ProtocolError::NotStreaming)?;
        let (header, payload) = self.read_message()?;
        self.check_request_id(request_id, header.request_id)?;
        match header.message_type {
            MessageType::Body => Ok(StreamChunk::Chunk(payload)),
            MessageType::End => {
                self.streaming = None;
                Ok(StreamChunk::Last {
                    end: RequestEnd::decode(&payload)?,
                })
            }
            MessageType::Error => {
                let error = ErrorReport::decode(&payload)?;
                Err(ProtocolError::Remote {
                    message: error.message,
                })
            }
            other => Err(ProtocolError::UnexpectedFrame { actual: other }),
        }
    }

    /// Ask an idle runtime for its health.
    ///
    /// # Errors
    ///
    /// A framing failure, or a `PONG` that does not arrive.
    pub fn ping(&mut self) -> Result<()> {
        self.require_handshake()?;
        self.send_json(MessageType::Ping, UNSOLICITED, b"")?;
        let (header, _) = self.read_message()?;
        match header.message_type {
            MessageType::Pong => Ok(()),
            other => Err(ProtocolError::NotA {
                expected: "PONG",
                actual: other,
            }),
        }
    }

    /// Send a control instruction.
    ///
    /// # Errors
    ///
    /// A framing failure, or a control that cannot be encoded.
    pub fn control(&mut self, control: &Control) -> Result<()> {
        self.require_handshake()?;
        let payload = control.encode()?;
        self.send_json(MessageType::Control, UNSOLICITED, &payload)
    }

    /// Write a frame the caller built, for a control plane that owns its own message set.
    ///
    /// # Errors
    ///
    /// Any I/O failure while flushing.
    pub fn write_message(
        &mut self,
        message_type: MessageType,
        request_id: u32,
        payload: &[u8],
    ) -> Result<()> {
        self.require_handshake()?;
        self.send_json(message_type, request_id, payload)
    }

    /// Flush anything buffered.
    ///
    /// A runtime treats end-of-stream as "you are done", so this is the first half of closing.
    ///
    /// # Errors
    ///
    /// Any I/O failure while flushing.
    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }

    /// Send one request's head and body, returning the request id it used.
    fn send_request(&mut self, head: &RequestHead, body: &[u8]) -> Result<u32> {
        let request_id = self.take_request_id();
        let payload = head.encode()?;
        self.send_json(MessageType::Request, request_id, &payload)?;
        if body.is_empty() && head.body_len.is_none() {
            // A streamed body ends at the LAST frame, so an empty one still needs the frame or the
            // runtime waits for a body that never comes.
            let mut header = Header::new(MessageType::Body, request_id, &[], self.checksum);
            header.flags |= flags::LAST;
            write_frame(&mut self.writer, header, &[])?;
            self.writer.flush()?;
        } else {
            self.send_body(request_id, body)?;
        }
        Ok(request_id)
    }

    fn take_request_id(&mut self) -> u32 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(FIRST_REQUEST_ID);
        id
    }

    fn require_handshake(&self) -> Result<()> {
        if self.handshaken {
            Ok(())
        } else {
            Err(ProtocolError::NotHandshaken)
        }
    }

    fn require_idle(&self) -> Result<()> {
        self.require_handshake()?;
        if self.streaming.is_some() {
            return Err(ProtocolError::NotIdle);
        }
        Ok(())
    }

    fn check_request_id(&self, expected: u32, actual: u32) -> Result<()> {
        if expected == actual {
            Ok(())
        } else {
            Err(ProtocolError::WrongRequestId { expected, actual })
        }
    }

    fn send_json(
        &mut self,
        message_type: MessageType,
        request_id: u32,
        payload: &[u8],
    ) -> Result<()> {
        let header = Header::new(message_type, request_id, payload, self.checksum);
        write_frame(&mut self.writer, header, payload)?;
        self.writer.flush()?;
        Ok(())
    }

    fn send_body(&mut self, request_id: u32, body: &[u8]) -> Result<()> {
        if body.is_empty() {
            return Ok(());
        }
        let chunk_count = body.len().div_ceil(MAX_BODY_CHUNK);
        for (index, chunk) in body.chunks(MAX_BODY_CHUNK).enumerate() {
            let mut header = Header::new(MessageType::Body, request_id, chunk, self.checksum);
            if index + 1 == chunk_count {
                header.flags |= flags::LAST;
            }
            write_frame(&mut self.writer, header, chunk)?;
            self.writer.flush()?;
        }
        Ok(())
    }

    /// Read one message, skipping telemetry.
    fn read_message(&mut self) -> Result<(Header, Vec<u8>)> {
        loop {
            let (header, payload) = self.read_frame()?;
            if matches!(header.message_type, MessageType::Log | MessageType::Metric) {
                continue;
            }
            return Ok((header, payload));
        }
    }

    /// Read one frame **without** skipping telemetry.
    fn read_frame(&mut self) -> Result<(Header, Vec<u8>)> {
        let Some(header) = read_header(&mut self.reader, self.checksum)? else {
            return Err(ProtocolError::Closed(
                "the runtime closed its output".into(),
            ));
        };
        let payload = read_payload(&mut self.reader, header.payload_len as usize)?;
        if !header.declares_no_checksum() {
            let computed = crc32c(&payload);
            if computed != header.checksum {
                return Err(ProtocolError::ChecksumMismatch {
                    request_id: header.request_id,
                    expected: header.checksum,
                    computed,
                });
            }
        }
        Ok((header, payload))
    }

    fn collect_body(&mut self, request_id: u32) -> Result<CollectedBody> {
        let mut collected = CollectedBody::default();
        loop {
            let (header, payload) = self.read_frame()?;
            self.check_request_id(request_id, header.request_id)?;
            match header.message_type {
                MessageType::Body => collected.body.extend_from_slice(&payload),
                MessageType::End => {
                    collected.end = RequestEnd::decode(&payload)?;
                    return Ok(collected);
                }
                MessageType::Log => collected.logs.push(LogRecord::decode(&payload)?),
                MessageType::Metric => collected.metrics.push(MetricRecord::decode(&payload)?),
                MessageType::Error => {
                    let error = ErrorReport::decode(&payload)?;
                    return Err(ProtocolError::Remote {
                        message: error.message,
                    });
                }
                other => return Err(ProtocolError::UnexpectedFrame { actual: other }),
            }
        }
    }
}

/// What remains of a buffered response once its head has been read.
#[derive(Default)]
struct CollectedBody {
    body: Vec<u8>,
    end: RequestEnd,
    logs: Vec<LogRecord>,
    metrics: Vec<MetricRecord>,
}

/// Reject a response whose body does not match its declaration.
///
/// A buffered answer has no `STREAMED` flag to consult — [`LanguageChannel::request`] collects
/// `END` itself — so the declaration is the whole check there.
fn check_declared_length(head: &ResponseHead, actual: usize) -> Result<()> {
    if let Some(declared) = head.body_len {
        if declared as usize != actual {
            return Err(ProtocolError::Remote {
                message: format!(
                    "the response declared a {declared} byte body but sent {actual} bytes"
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn head() -> RequestHead {
        RequestHead {
            method: "GET".into(),
            uri: "/".into(),
            headers: Vec::new(),
            body_len: Some(0),
            is_secure: false,
            remote_addr: None,
            script: None,
            mode: Some("worker".into()),
        }
    }

    /// A channel whose "runtime" end is a fixed byte stream, used only by the read paths.
    fn reading(
        frames: &[(MessageType, u16, Vec<u8>)],
    ) -> LanguageChannel<Cursor<Vec<u8>>, Vec<u8>> {
        let mut bytes = Vec::new();
        for (message_type, extra_flags, payload) in frames {
            let mut header = Header::new(*message_type, 1, payload, Checksum::Required);
            header.flags |= extra_flags;
            write_frame(&mut bytes, header, payload).unwrap();
        }
        let mut channel = LanguageChannel::new(Cursor::new(bytes), Vec::new());
        channel.handshaken = true;
        channel
    }

    fn encoded_head(status: u16, body_len: Option<u64>) -> Vec<u8> {
        ResponseHead {
            status,
            headers: Vec::new(),
            body_len,
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn a_body_that_disagrees_with_its_declared_length_is_refused() {
        let error = check_declared_length(
            &ResponseHead {
                status: 200,
                headers: Vec::new(),
                body_len: Some(9),
            },
            3,
        );
        assert!(error.is_err());
    }

    #[test]
    fn an_empty_body_is_legal_when_it_declares_zero() {
        assert!(check_declared_length(
            &ResponseHead {
                status: 204,
                headers: Vec::new(),
                body_len: Some(0),
            },
            0,
        )
        .is_ok());
    }

    #[test]
    fn request_ids_are_allocated_from_one_and_never_zero() {
        let mut channel = LanguageChannel::new(Cursor::new(Vec::new()), Vec::new());
        assert_eq!(channel.take_request_id(), 1);
        assert_eq!(channel.take_request_id(), 2);
    }

    #[test]
    fn a_stream_is_only_readable_while_one_is_open() {
        let mut channel = reading(&[]);
        assert!(matches!(
            channel.next_chunk().unwrap_err(),
            ProtocolError::NotStreaming
        ));
    }

    #[test]
    fn a_second_request_is_refused_while_a_stream_is_open() {
        let mut channel = reading(&[]);
        channel.streaming = Some(1);
        assert!(matches!(
            channel.request(&head(), &[]).unwrap_err(),
            ProtocolError::NotIdle
        ));
    }

    #[test]
    fn a_handshake_is_required_before_a_request() {
        let mut channel = LanguageChannel::new(Cursor::new(Vec::new()), Vec::new());
        assert!(matches!(
            channel.request(&head(), &[]).unwrap_err(),
            ProtocolError::NotHandshaken
        ));
    }

    #[test]
    fn a_buffered_body_is_collected_and_its_length_checked() {
        // `collect_body` starts after the head has been read, so the scripted stream contains only
        // the frames that follow it.
        let mut channel = reading(&[
            (MessageType::Body, flags::LAST, b"hello".to_vec()),
            (
                MessageType::End,
                0,
                RequestEnd {
                    keep_alive: true,
                    ..Default::default()
                }
                .encode()
                .unwrap(),
            ),
        ]);
        let collected = channel.collect_body(1).unwrap();
        assert_eq!(collected.body, b"hello");
        assert!(collected.end.keep_alive);
        assert!(collected.logs.is_empty() && collected.metrics.is_empty());
    }

    #[test]
    fn telemetry_between_frames_is_collected_not_dropped() {
        let log = LogRecord {
            level: 3,
            message: "between".into(),
            target: None,
        }
        .encode()
        .unwrap();
        let mut channel = reading(&[
            (MessageType::Log, 0, log),
            (MessageType::Body, 0, b"ab".to_vec()),
            (MessageType::End, 0, RequestEnd::default().encode().unwrap()),
        ]);
        let collected = channel.collect_body(1).unwrap();
        assert_eq!(collected.body, b"ab");
        assert_eq!(collected.logs.len(), 1);
        assert_eq!(collected.logs[0].message, "between");
    }

    #[test]
    fn an_end_before_the_response_head_is_refused() {
        let mut channel =
            reading(&[(MessageType::End, 0, RequestEnd::default().encode().unwrap())]);
        assert!(matches!(
            channel.request(&head(), &[]).unwrap_err(),
            ProtocolError::Remote { .. }
        ));
    }

    #[test]
    fn a_pong_is_required_rather_than_any_answer() {
        let mut channel = reading(&[(MessageType::Response, 0, encoded_head(200, Some(0)))]);
        assert!(matches!(
            channel.ping().unwrap_err(),
            ProtocolError::NotA { .. }
        ));
    }

    #[test]
    fn a_streamed_body_reads_chunks_until_end() {
        let mut channel = reading(&[
            (MessageType::Body, 0, b"one".to_vec()),
            (MessageType::Body, flags::LAST, b"two".to_vec()),
            (MessageType::End, 0, RequestEnd::default().encode().unwrap()),
        ]);
        channel.streaming = Some(1);
        assert_eq!(
            channel.next_chunk().unwrap(),
            StreamChunk::Chunk(b"one".to_vec())
        );
        assert_eq!(
            channel.next_chunk().unwrap(),
            StreamChunk::Chunk(b"two".to_vec())
        );
        assert!(matches!(
            channel.next_chunk().unwrap(),
            StreamChunk::Last { .. }
        ));
        assert!(!channel.is_streaming());
    }
}
