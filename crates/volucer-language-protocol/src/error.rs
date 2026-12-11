//! Errors from the language protocol.
//!
//! The distinction that matters is between a *framing* failure (the stream is unusable, terminate
//! the runtime) and a *message* failure (one request was bad, the runtime is fine).
//! [`ProtocolError::is_fatal`] draws that line so a supervisor can decide whether to restart the
//! runtime or answer a single request with an error.

use crate::header::MessageType;

/// A language-protocol failure.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("unsupported protocol version {found} (this build speaks {expected})")]
    UnsupportedVersion { found: u8, expected: u8 },

    #[error("unknown message type {0}")]
    UnknownMessageType(u8),

    #[error("expected {expected}, got {actual:?}")]
    NotA {
        expected: &'static str,
        actual: MessageType,
    },

    #[error("frame at offset {offset} is truncated: header claims {needed} bytes")]
    TruncatedFrame { offset: usize, needed: usize },

    #[error("the stream ended in the middle of a frame header")]
    TruncatedHeader,

    #[error(
        "payload checksum mismatch on request {request_id}: expected {expected:#010x}, \
         computed {computed:#010x}"
    )]
    ChecksumMismatch {
        request_id: u32,
        expected: u32,
        computed: u32,
    },

    #[error("a frame from request {request_id} declares no checksum, which this end requires")]
    UncheckedFrame { request_id: u32 },

    #[error("payload is {size} bytes, more than the {max} byte limit")]
    PayloadTooLarge { size: usize, max: usize },

    #[error("payload is not valid UTF-8: {0}")]
    NotUtf8(#[from] std::str::Utf8Error),

    #[error("payload is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("frame {message_type:?} may not carry the STREAMED flag")]
    UnexpectedStreamed { message_type: MessageType },

    #[error("the runtime answered request {expected} but we asked for {actual}")]
    WrongRequestId { expected: u32, actual: u32 },

    #[error("the runtime reported an error: {message}")]
    Remote { message: String },

    #[error("the language runtime closed its output: {0}")]
    Closed(String),

    #[error(
        "the runtime sent {actual:?} while answering a request, which is not part of an answer"
    )]
    UnexpectedFrame { actual: MessageType },

    #[error("the handshake did not reach HELLO_ACK: got {actual:?}")]
    HandshakeAborted { actual: MessageType },

    #[error("no handshake has completed on this connection")]
    NotHandshaken,

    #[error("a streamed body is already being read on this connection")]
    NotIdle,

    #[error("no streamed body is open on this connection")]
    NotStreaming,

    #[error("an I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl ProtocolError {
    /// Whether this failure makes the stream unusable.
    ///
    /// Framing failures are fatal: a desynchronised frame stream cannot be resynchronised, so the
    /// runtime must be replaced. [`ProtocolError::Remote`] is not — it is one request's answer.
    #[must_use]
    pub fn is_fatal(&self) -> bool {
        !matches!(self, ProtocolError::Remote { .. })
    }
}

/// The crate's result type.
pub type Result<T> = std::result::Result<T, ProtocolError>;
