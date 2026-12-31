//! The runtime half of the protocol: the mirror of [`LanguageChannel`](crate::LanguageChannel).
//!
//! Both halves live in one crate on purpose. The wire format has exactly two implementations, and
//! a second crate holding one of them is how the two drift: a header field added on the client side
//! and not on the server side fails as a desynchronised connection rather than as a compile error.
//! Here the same [`Header`], [`flags`] and message types are used by both, so a change that only one
//! side learned does not build.
//!
//! The shape of a runtime's life:
//!
//! ```text
//!   accept()          ── read HELLO, answer HELLO_ACK, settle the checksum policy
//!   next()            ── REQUEST or CONTROL (a PING is answered internally)
//!   read_body()       ── the request's BODY frames, through the one carrying LAST
//!   respond*()        ── RESPONSE, BODY…, END
//! ```

use std::io::{BufReader, BufWriter, Read, Write};

use crate::error::{ProtocolError, Result};
use crate::header::{
    crc32c, flags, read_header, read_payload, write_frame, Checksum, Header, MessageType,
    PROTOCOL_VERSION,
};
use crate::message::{Control, Hello, HelloAck, Json, RequestEnd, RequestHead, ResponseHead};

/// The capacity of the runtime's buffers, matching the client's.
const BUFFER_CAPACITY: usize = 8 * 1024;

/// What a runtime is asked to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    /// Serve one request; read its body with [`RuntimeChannel::read_body`].
    Request(RequestHead),
    /// A control instruction: drain, recycle, or a metrics scrape.
    Control(Control),
}

/// The runtime end of one connection.
pub struct RuntimeChannel<R: Read, W: Write> {
    reader: BufReader<R>,
    writer: BufWriter<W>,
    checksum: Checksum,
    handshaken: bool,
    /// The request being served; `0` before the first one.
    request_id: u32,
}

impl<R: Read, W: Write> std::fmt::Debug for RuntimeChannel<R, W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeChannel")
            .field("checksum", &self.checksum)
            .field("handshaken", &self.handshaken)
            .finish_non_exhaustive()
    }
}

impl<R: Read, W: Write> RuntimeChannel<R, W> {
    /// Wrap a connected client's two halves, buffered.
    pub fn new(reader: R, writer: W) -> Self {
        RuntimeChannel {
            reader: BufReader::with_capacity(BUFFER_CAPACITY, reader),
            writer: BufWriter::with_capacity(BUFFER_CAPACITY, writer),
            checksum: Checksum::Required,
            handshaken: false,
            request_id: 0,
        }
    }

    /// The checksum policy the handshake settled on.
    #[must_use]
    pub fn checksum(&self) -> Checksum {
        self.checksum
    }

    /// Read `HELLO` and answer it.
    ///
    /// `ack` describes this runtime. Its `protocol_version` and `no_checksum` fields are set here
    /// rather than trusted from the caller: the version is what this build speaks, and the checksum
    /// answer is the intersection of the offer and what this build supports.
    ///
    /// The answer always carries a real checksum, because both ends are still verifying at the
    /// moment the agreement is exchanged. Only afterwards does the negotiated policy apply.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::NotA`] when the first frame is not `HELLO`, and any framing failure.
    pub fn accept(&mut self, ack: &HelloAck) -> Result<Hello> {
        let (header, payload) = self.read_frame()?;
        if header.message_type != MessageType::Hello {
            return Err(ProtocolError::NotA {
                expected: "HELLO",
                actual: header.message_type,
            });
        }
        let hello = Hello::decode(&payload)?;
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion {
                found: hello.protocol_version,
                expected: PROTOCOL_VERSION,
            });
        }

        let answer = HelloAck {
            protocol_version: PROTOCOL_VERSION,
            // Intersection of the client's offer and what the caller's ack allows: a runtime that
            // wants checksums required cannot have them switched off by the client alone.
            no_checksum: ack.no_checksum && hello.no_checksum,
            ..ack.clone()
        };
        let encoded = answer.encode()?;
        let header = Header::new(MessageType::HelloAck, 0, &encoded, Checksum::Required);
        write_frame(&mut self.writer, header, &encoded)?;
        self.writer.flush()?;

        self.checksum = Checksum::from_handshake(hello.no_checksum, answer.no_checksum);
        self.handshaken = true;
        Ok(hello)
    }

    /// Read the next instruction, answering a `PING` on the way.
    ///
    /// `None` is a clean end of stream: the client closed the connection, which is how a runtime is
    /// told to stop.
    /// # Errors
    ///
    /// [`ProtocolError::NotHandshaken`] before [`Self::accept`], and any framing failure.
    pub fn read_instruction(&mut self) -> Result<Option<Inbound>> {
        self.require_handshake()?;
        loop {
            let Some((header, payload)) = self.try_read_frame()? else {
                return Ok(None);
            };
            match header.message_type {
                MessageType::Request => {
                    self.request_id = header.request_id;
                    return Ok(Some(Inbound::Request(RequestHead::decode(&payload)?)));
                }
                MessageType::Control => {
                    return Ok(Some(Inbound::Control(Control::decode(&payload)?)))
                }
                MessageType::Ping => {
                    let header = Header::new(MessageType::Pong, 0, &[], self.checksum);
                    write_frame(&mut self.writer, header, &[])?;
                    self.writer.flush()?;
                }
                // The client never sends telemetry; a peer that echoes it must not derail the loop.
                MessageType::Log | MessageType::Metric => {}
                other => return Err(ProtocolError::UnexpectedFrame { actual: other }),
            }
        }
    }

    /// Read a request's body.
    ///
    /// `expected` is the head's declared length. `Some(0)` returns immediately without touching the
    /// connection, because a zero-length body is a real answer and waiting for a frame that will
    /// never come would deadlock the request.
    ///
    /// # Errors
    ///
    /// Any framing failure, or a body that stops before its `LAST` frame.
    pub fn read_body(&mut self, expected: Option<u64>) -> Result<Vec<u8>> {
        if expected == Some(0) {
            return Ok(Vec::new());
        }
        let mut body = Vec::new();
        loop {
            let (header, payload) = self.read_frame()?;
            match header.message_type {
                MessageType::Body => {
                    body.extend_from_slice(&payload);
                    if header.flags & flags::LAST != 0 {
                        return Ok(body);
                    }
                }
                MessageType::Request => {
                    return Err(ProtocolError::Remote {
                        message: "the client sent a second request before the first body ended"
                            .into(),
                    })
                }
                other => return Err(ProtocolError::UnexpectedFrame { actual: other }),
            }
        }
    }

    /// Write a whole response: head, body and `END`.
    ///
    /// The body's length is declared, so the client can size its read before a byte arrives.
    ///
    /// # Errors
    ///
    /// Any framing failure.
    pub fn respond(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        body: &[u8],
        end: &RequestEnd,
    ) -> Result<()> {
        let head = ResponseHead {
            status,
            headers,
            body_len: Some(body.len() as u64),
        };
        let payload = head.encode()?;
        let header = Header::new(
            MessageType::Response,
            self.request_id,
            &payload,
            self.checksum,
        );
        write_frame(&mut self.writer, header, &payload)?;

        let chunk_count = body.len().div_ceil(crate::MAX_BODY_CHUNK);
        for (index, chunk) in body.chunks(crate::MAX_BODY_CHUNK).enumerate() {
            let mut header = Header::new(MessageType::Body, self.request_id, chunk, self.checksum);
            if index + 1 == chunk_count {
                header.flags |= flags::LAST;
            }
            write_frame(&mut self.writer, header, chunk)?;
        }

        self.write_end(end)
    }

    /// Open a streamed response whose length is not yet known.
    ///
    /// Ends the body at `finish`; the client reads chunks until `END`, which is the only end signal
    /// a streamed body has.
    ///
    /// # Errors
    ///
    /// Any framing failure.
    pub fn respond_stream(&mut self, status: u16, headers: Vec<(String, String)>) -> Result<()> {
        let head = ResponseHead {
            status,
            headers,
            body_len: None,
        };
        let payload = head.encode()?;
        let mut header = Header::new(
            MessageType::Response,
            self.request_id,
            &payload,
            self.checksum,
        );
        header.flags |= flags::STREAMED;
        write_frame(&mut self.writer, header, &payload)?;
        self.writer.flush()?;
        Ok(())
    }

    /// Write one piece of a streamed response.
    ///
    /// # Errors
    ///
    /// Any framing failure.
    pub fn stream_chunk(&mut self, data: &[u8], last: bool) -> Result<()> {
        let mut header = Header::new(MessageType::Body, self.request_id, data, self.checksum);
        if last {
            header.flags |= flags::LAST;
        }
        write_frame(&mut self.writer, header, data)?;
        self.writer.flush()?;
        Ok(())
    }

    /// Close a response with `END`.
    ///
    /// # Errors
    ///
    /// Any framing failure.
    pub fn finish(&mut self, end: &RequestEnd) -> Result<()> {
        self.write_end(end)
    }

    /// Report one request's failure without breaking the connection.
    ///
    /// # Errors
    ///
    /// Any framing failure.
    pub fn fail(&mut self, message: &str, fatal: bool) -> Result<()> {
        let payload = crate::message::ErrorReport {
            message: message.to_owned(),
            fatal,
        }
        .encode()?;
        let header = Header::new(MessageType::Error, self.request_id, &payload, self.checksum);
        write_frame(&mut self.writer, header, &payload)?;
        self.writer.flush()?;
        Ok(())
    }

    /// Send one log line, as telemetry rather than as part of an answer.
    ///
    /// The client skips these while reading a body, so this cannot derail a response — which is the
    /// reason PHP's error-log lines can be forwarded *before* the response without the client having
    /// to know they are coming.
    ///
    /// Unsolicited: request id `0`, because a log line belongs to the connection rather than to a
    /// request the client may already have finished.
    ///
    /// # Errors
    ///
    /// Any framing failure.
    pub fn log(&mut self, line: &str) -> Result<()> {
        let payload = crate::message::LogRecord {
            // 3 is `INFO` in `tracing`'s numbering, which is what the field documents.
            level: 3,
            message: line.trim_end_matches('\n').to_string(),
            target: Some("php".to_string()),
        }
        .encode()?;
        let header = Header::new(
            MessageType::Log,
            crate::channel::UNSOLICITED,
            &payload,
            self.checksum,
        );
        write_frame(&mut self.writer, header, &payload)?;
        self.writer.flush()?;
        Ok(())
    }

    /// The request id of the request being served.
    ///
    /// Set by [`Self::read_instruction`]; `0` before the first request, which is the unsolicited id
    /// and can never collide with a real request (those start at 1).
    #[must_use]
    pub fn request_id(&self) -> u32 {
        self.request_id
    }

    fn write_end(&mut self, end: &RequestEnd) -> Result<()> {
        let payload = end.encode()?;
        let header = Header::new(MessageType::End, self.request_id, &payload, self.checksum);
        write_frame(&mut self.writer, header, &payload)?;
        self.writer.flush()?;
        Ok(())
    }

    fn require_handshake(&self) -> Result<()> {
        if self.handshaken {
            Ok(())
        } else {
            Err(ProtocolError::NotHandshaken)
        }
    }

    /// Read one frame, treating a clean end of stream as `None`.
    fn try_read_frame(&mut self) -> Result<Option<(Header, Vec<u8>)>> {
        let Some(header) = read_header(&mut self.reader, self.checksum)? else {
            return Ok(None);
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
        Ok(Some((header, payload)))
    }

    /// Read one frame, where a clean end of stream is an error.
    fn read_frame(&mut self) -> Result<(Header, Vec<u8>)> {
        self.try_read_frame()?
            .ok_or_else(|| ProtocolError::Closed("the client closed its input".into()))
    }
}
