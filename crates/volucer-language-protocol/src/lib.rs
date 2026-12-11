//! The Volucer language protocol: how Volucer and a language runtime plugin talk.
//!
//! Volucer's existing backends each own a different transport — pipes for `worker`, a relay for
//! `attach`, FastCGI for `php-cgi` — and each has a PHP-shaped or CGI-shaped message set. A
//! language *plugin* is different in one respect that matters here: it is not PHP. It is a runtime
//! for one language and one version, and Volucer speaks to it over a protocol that knows nothing
//! about either.
//!
//! ```text
//!   volucer ──HELLO────────►  runtime
//!           ◄──HELLO_ACK──
//!           ──REQUEST────►
//!           ──BODY…──────►
//!           ◄──RESPONSE──
//!           ◄──BODY…─────
//!           ◄──END───────
//!           ──CONTROL────►  (drain, recycle, metrics)
//! ```
//!
//! Four properties are load-bearing and the reason this is a crate rather than a module inside a
//! backend:
//!
//! - **The head is JSON, the body is bytes.** A head is small and read once per request, so a
//!   schema-less head lets an optional field land without a protocol bump. The body is the hot path
//!   and never crosses a JSON encoder.
//! - **`body_len` is authoritative, and the last body frame is flagged anyway.** The length lets a
//!   reader size its read and detect a truncated body; the flag catches a desynchronised stream
//!   that still happens to parse.
//! - **A streamed response needs no length.** A runtime that generates its body as it goes sets
//!   [`flags::STREAMED`] and ends at the frame carrying [`flags::LAST`].
//! - **Telemetry is unsolicited and skippable.** A log line may arrive between any two frames of an
//!   exchange, so a reader that only wants an answer skips it rather than failing the request.
//!
//! The wire format is pinned by the tests in [`header`] and [`channel`], and the two sides of it
//! are this crate and the runtime implementing [`LanguageChannel`]'s peer.

pub mod channel;
pub mod error;
pub mod header;
pub mod message;
pub mod runtime;

pub use channel::{
    LanguageChannel, StreamChunk, StreamedResponse, WorkerResponse, FIRST_REQUEST_ID, UNSOLICITED,
};
pub use error::{ProtocolError, Result};
pub use header::{
    crc32c, flags, read_header, read_payload, write_frame, Checksum, Header, MessageType,
    HEADER_LEN, MAX_BODY_CHUNK, MAX_PAYLOAD_LEN, PROTOCOL_VERSION,
};
pub use message::{
    Control, ErrorReport, Hello, HelloAck, Json, LogRecord, MetricRecord, RequestEnd, RequestHead,
    ResponseHead,
};
pub use runtime::{Inbound, RuntimeChannel};
