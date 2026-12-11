//! The 16-byte frame header and the message type table.
//!
//! The layout deliberately mirrors Volucer's worker protocol (`volucer-worker`), because the same
//! kind of code reads both and a second, gratuitously different header would be a second set of
//! off-by-one bugs. What differs is the message set: nothing here is PHP-specific.
//!
//! ```text
//! offset size field
//! 0      4    payload_len      (payload bytes, excluding this header)
//! 4      1    protocol_version (must be PROTOCOL_VERSION)
//! 5      1    message_type     (see MessageType)
//! 6      2    flags            (see flags::*)
//! 8      4    request_id       (0 for unsolicited / control frames)
//! 12     4    crc32c(payload)  (detects truncation and corruption)
//! ```

use std::io::{Read, Write};

use crate::error::{ProtocolError, Result};

/// The protocol version this crate speaks.
///
/// A runtime refuses a handshake with any other value rather than negotiating: the framing is the
/// thing both sides must agree on before any other message means anything.
pub const PROTOCOL_VERSION: u8 = 1;

/// The size of a frame header on the wire.
pub const HEADER_LEN: usize = 16;

/// Refuse absurd payloads before allocating.
///
/// A corrupt `payload_len` must not make the reader allocate at will. Body data is streamed in
/// [`MAX_BODY_CHUNK`] pieces, so no correct peer reaches this limit.
pub const MAX_PAYLOAD_LEN: usize = 64 * 1024 * 1024;

/// The largest body slice sent in one frame.
pub const MAX_BODY_CHUNK: usize = 64 * 1024;

/// Bits in the `flags` field.
pub mod flags {
    /// The payload is one chunk of a larger logical message.
    pub const CHUNKED: u16 = 0b0000_0001;
    /// This is the last chunk of a logical message.
    pub const LAST: u16 = 0b0000_0010;
    /// The sender is reporting a failure; the payload is an `Error` description.
    pub const ERROR: u16 = 0b0000_0100;
    /// The `crc32c` field is not meaningful for this frame and must not be verified.
    ///
    /// Set only when the checksum was turned off at handshake, and only by a peer that allows it.
    ///
    /// A **flag rather than a zero checksum**, because `crc32c("") == 0` is already a real
    /// checksum carried by every empty-payload frame. Using zero as the sentinel would make a
    /// correctly checksummed frame indistinguishable from an unchecked one.
    pub const NO_CHECKSUM: u16 = 0b0000_1000;
    /// A `Response` head describes a body whose length is **not** declared.
    ///
    /// `body_len: 0` with this bit clear is a correctly empty body. A reader that read every zero
    /// as "stream me bytes" would consume the next request's frames as this response's body.
    pub const STREAMED: u16 = 0b0001_0000;
}

/// What a frame carries.
///
/// The numbering is part of the protocol: a second implementation must use the same values, so
/// these must never be reordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum MessageType {
    /// Client → runtime: open the session and state this connection's terms.
    Hello = 1,
    /// Runtime → client: the runtime's identity, versions and capabilities.
    HelloAck = 2,
    /// Client → runtime: serve this request (JSON head, body in following frames).
    Request = 3,
    /// Runtime → client: the response head for a request.
    Response = 4,
    /// Either direction: raw bytes belonging to the request or response in flight.
    Body = 5,
    /// Runtime → client: the request is complete, with the runtime's own accounting.
    End = 6,
    /// Either direction: is the peer alive?
    Ping = 7,
    /// Either direction: yes.
    Pong = 8,
    /// Client → runtime: drain, recycle or shut down.
    Control = 9,
    /// Either direction: a failure description.
    Error = 10,
    /// Runtime → client: an unsolicited log line.
    Log = 11,
    /// Runtime → client: an unsolicited metric sample.
    Metric = 12,
}

impl MessageType {
    /// The protocol name, for logs and error messages.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            MessageType::Hello => "HELLO",
            MessageType::HelloAck => "HELLO_ACK",
            MessageType::Request => "REQUEST",
            MessageType::Response => "RESPONSE",
            MessageType::Body => "BODY",
            MessageType::End => "END",
            MessageType::Ping => "PING",
            MessageType::Pong => "PONG",
            MessageType::Control => "CONTROL",
            MessageType::Error => "ERROR",
            MessageType::Log => "LOG",
            MessageType::Metric => "METRIC",
        }
    }

    /// Decode a wire value.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::UnknownMessageType`] for a value this build does not define.
    pub fn from_u8(value: u8) -> Result<Self> {
        Ok(match value {
            1 => MessageType::Hello,
            2 => MessageType::HelloAck,
            3 => MessageType::Request,
            4 => MessageType::Response,
            5 => MessageType::Body,
            6 => MessageType::End,
            7 => MessageType::Ping,
            8 => MessageType::Pong,
            9 => MessageType::Control,
            10 => MessageType::Error,
            11 => MessageType::Log,
            12 => MessageType::Metric,
            other => return Err(ProtocolError::UnknownMessageType(other)),
        })
    }
}

/// Whether a frame's `crc32c` field must be verified.
///
/// Two states rather than a boolean on the read path because the difference is a *policy*:
/// [`Checksum::Required`] means a frame claiming [`flags::NO_CHECKSUM`] is a protocol violation,
/// which is what stops a peer from unilaterally disabling the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Checksum {
    /// Every frame must carry a verified checksum; one claiming otherwise is refused.
    #[default]
    Required,
    /// A frame that does not claim [`flags::NO_CHECKSUM`] is still verified; one that does is
    /// accepted without verification.
    Optional,
}

impl Checksum {
    /// The policy a handshake settled on.
    ///
    /// Only both halves together turn verification off, which is the safe direction: an `ack` from
    /// a runtime that did not understand the field decodes as `false` and keeps this end verifying.
    #[must_use]
    pub fn from_handshake(offered: bool, acknowledged: bool) -> Self {
        if offered && acknowledged {
            Checksum::Optional
        } else {
            Checksum::Required
        }
    }
}

/// A decoded frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Payload length, excluding this header.
    pub payload_len: u32,
    /// Protocol version the sender speaks.
    pub version: u8,
    /// What the frame carries.
    pub message_type: MessageType,
    /// See [`flags`].
    pub flags: u16,
    /// The request this frame belongs to; `0` for unsolicited frames.
    pub request_id: u32,
    /// `crc32c` of the payload.
    pub checksum: u32,
}

impl Header {
    /// Build a header for `payload`.
    ///
    /// # Panics
    ///
    /// Never in practice: [`MAX_PAYLOAD_LEN`] is enforced by the callers that cut a body into
    /// [`MAX_BODY_CHUNK`] pieces, and a payload above it is a programming error rather than
    /// runtime input.
    #[must_use]
    pub fn new(
        message_type: MessageType,
        request_id: u32,
        payload: &[u8],
        checksum: Checksum,
    ) -> Self {
        let omitted = checksum == Checksum::Optional;
        Header {
            payload_len: u32::try_from(payload.len()).unwrap_or(u32::MAX),
            version: PROTOCOL_VERSION,
            message_type,
            flags: if omitted { flags::NO_CHECKSUM } else { 0 },
            request_id,
            checksum: if omitted { 0 } else { crc32c(payload) },
        }
    }

    /// Whether this frame declares that it carries no checksum.
    #[must_use]
    pub fn declares_no_checksum(self) -> bool {
        self.flags & flags::NO_CHECKSUM != 0
    }

    /// Encode the header's sixteen bytes.
    ///
    /// Little-endian because every supported target is little-endian in practice and the fields
    /// are then fixed-size loads rather than a byte accumulator; a big-endian host would lose a
    /// memcpy, never correctness.
    #[must_use]
    pub fn encode(self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..4].copy_from_slice(&self.payload_len.to_le_bytes());
        out[4] = self.version;
        out[5] = self.message_type as u8;
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..12].copy_from_slice(&self.request_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.checksum.to_le_bytes());
        out
    }

    /// Decode a header and enforce the framing rules that need no payload.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::UnsupportedVersion`], [`ProtocolError::UnknownMessageType`],
    /// [`ProtocolError::PayloadTooLarge`], or [`ProtocolError::UncheckedFrame`] for a frame that
    /// declares no checksum while `policy` requires one.
    pub fn decode(bytes: &[u8; HEADER_LEN], policy: Checksum) -> Result<Self> {
        let payload_len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let version = bytes[4];
        let message_type = MessageType::from_u8(bytes[5])?;
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        let request_id = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let checksum = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);

        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion {
                found: version,
                expected: PROTOCOL_VERSION,
            });
        }
        let len = payload_len as usize;
        if len > MAX_PAYLOAD_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                size: len,
                max: MAX_PAYLOAD_LEN,
            });
        }
        let header = Header {
            payload_len,
            version,
            message_type,
            flags,
            request_id,
            checksum,
        };
        if policy == Checksum::Required && header.declares_no_checksum() {
            return Err(ProtocolError::UncheckedFrame { request_id });
        }
        Ok(header)
    }
}

/// `crc32c` of `bytes` (Castagnoli), the same polynomial Volucer's worker protocol uses.
#[must_use]
pub fn crc32c(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
}

/// Write one header and its payload.
///
/// The payload is not buffered here: the caller's writer decides. The caller flushes after the
/// frames that make up one message.
///
/// # Errors
///
/// Any I/O failure from `writer`.
pub fn write_frame(writer: &mut impl Write, header: Header, payload: &[u8]) -> Result<()> {
    writer.write_all(&header.encode())?;
    writer.write_all(payload)?;
    Ok(())
}

/// Read one header.
///
/// Returns `Ok(None)` for a clean end of stream **before the first byte**, which is how a runtime
/// is told to stop. A stream that ends part-way through a header is an error, not a close.
///
/// # Errors
///
/// Any I/O failure, or a header this build refuses.
pub fn read_header(reader: &mut impl Read, policy: Checksum) -> Result<Option<Header>> {
    let mut bytes = [0u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        match reader.read(&mut bytes[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(ProtocolError::TruncatedHeader),
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(Header::decode(&bytes, policy)?))
}

/// Read one payload of `len` bytes.
///
/// # Errors
///
/// [`ProtocolError::TruncatedFrame`] when the stream ends early, or any I/O failure.
pub fn read_payload(reader: &mut impl Read, len: usize) -> Result<Vec<u8>> {
    let mut payload = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        match reader.read(&mut payload[filled..]) {
            Ok(0) => {
                return Err(ProtocolError::TruncatedFrame {
                    offset: filled,
                    needed: len,
                })
            }
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(payload)
}
