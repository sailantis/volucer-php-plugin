//! The message payloads, as typed values over the frame codec.
//!
//! Payloads are JSON except body data, which is raw bytes. JSON is chosen for the *head* of a
//! message for the same reason Volucer's worker protocol chose it: a head is small, it is read
//! once per request, and a schema-less head lets a new optional field land without a new message
//! type or a protocol bump. The hot path is the body, and the body is never JSON.

use serde::{Deserialize, Serialize};

/// A protocol message body that is JSON on the wire.
pub trait Json: Sized + Serialize + for<'de> Deserialize<'de> {
    /// Serialize with the same options on both ends.
    ///
    /// `JSON_UNESCAPED_SLASHES`' equivalent is set so a URI with a slash is not escaped into six
    /// bytes per separator, and `to_vec` keeps a body byte string from a JSON string's UTF-8
    /// validation round trip.
    ///
    /// # Errors
    ///
    /// [`serde_json::Error`] when a value cannot be represented.
    fn encode(&self) -> crate::error::Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(Into::into)
    }

    /// Decode a payload.
    ///
    /// # Errors
    ///
    /// [`serde_json::Error`] for a malformed payload.
    fn decode(bytes: &[u8]) -> crate::error::Result<Self> {
        serde_json::from_slice(bytes).map_err(Into::into)
    }
}

/// What a client sends to open a session and state its terms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Hello {
    /// The protocol version the client speaks.
    pub protocol_version: u8,
    /// Whether the client offers to omit per-frame checksums.
    ///
    /// Off by default. The runtime may agree in [`HelloAck::no_checksum`], and only agreement from
    /// both sides turns verification off.
    #[serde(default)]
    pub no_checksum: bool,
    /// The smallest major/minor plugin ABI the client accepts, as `MMmmmmmm`.
    ///
    /// A runtime whose ABI is older refuses the handshake; a newer additive minor is fine.
    #[serde(default)]
    pub plugin_abi: u32,
}

/// What a runtime answers with: who it is and what it can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloAck {
    /// The protocol version the runtime speaks.
    pub protocol_version: u8,
    /// The runtime's identity, e.g. `volucer-php`.
    pub runtime: String,
    /// The language, e.g. `php`.
    pub language: String,
    /// The language version, e.g. `8.5.12`.
    pub language_version: String,
    /// Whether the runtime agrees to omit per-frame checksums.
    #[serde(default)]
    pub no_checksum: bool,
    /// The plugin ABI this runtime implements, as `MMmmmmmm`.
    #[serde(default)]
    pub plugin_abi: u32,
    /// The execution modes this runtime supports, e.g. `["worker", "per_request"]`.
    #[serde(default)]
    pub modes: Vec<String>,
    /// The optional protocol capabilities this runtime supports.
    ///
    /// A client must not use a capability the runtime did not name. The list is additive: new
    /// strings are a minor feature rather than a protocol bump, and an unknown string is ignored.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// The head of a request: everything except its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestHead {
    /// The HTTP method.
    pub method: String,
    /// The request target: path plus query string, as sent.
    pub uri: String,
    /// Request headers, in received order and with repeated fields preserved.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// The body's length, when it is known.
    ///
    /// `None` means the body is streamed and ends at the `Body` frame carrying `LAST`. It is
    /// **absent rather than zero**, because a zero-length body is a real answer (`GET`, `204`) and
    /// a reader that treated zero as "stream me bytes" would consume the next request's frames.
    #[serde(default)]
    pub body_len: Option<u64>,
    /// Whether the client connection was secure.
    #[serde(default)]
    pub is_secure: bool,
    /// The peer address, when there is one.
    #[serde(default)]
    pub remote_addr: Option<String>,
    /// The script or entry point to execute, for a runtime that selects one per request.
    #[serde(default)]
    pub script: Option<String>,
    /// Which execution mode this request asks for: `worker` or `per_request`.
    #[serde(default)]
    pub mode: Option<String>,
}

/// The head of a response: everything except its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseHead {
    /// The HTTP status code.
    pub status: u16,
    /// Response headers, with repeated fields preserved.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// The body's length, when it is known.
    ///
    /// `None` together with [`crate::header::flags::STREAMED`] means the body ends at `LAST`.
    #[serde(default)]
    pub body_len: Option<u64>,
}

/// The terminal frame of one exchange: the runtime's own accounting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RequestEnd {
    /// The application's own status, where the runtime distinguishes it from the HTTP status.
    #[serde(default)]
    pub app_status: i32,
    /// How long the runtime spent on the request, in microseconds.
    #[serde(default)]
    pub duration_us: u64,
    /// The peak memory figure the runtime reports, in bytes.
    #[serde(default)]
    pub peak_memory_bytes: u64,
    /// Whether the runtime is willing to serve another request on this connection.
    #[serde(default = "default_true")]
    pub keep_alive: bool,
}

fn default_true() -> bool {
    true
}

/// A control instruction from the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "control", rename_all = "snake_case")]
pub enum Control {
    /// Stop accepting new requests once the in-flight ones finish.
    Drain {
        /// How long the runtime may take to finish, in milliseconds.
        #[serde(default)]
        deadline_ms: u64,
    },
    /// Replace the process after this exchange.
    Recycle,
    /// Answer a metrics scrape with a [`Metric`] list.
    Metrics,
}

/// One log line from the runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    /// The severity, matching `tracing`'s numeric levels.
    pub level: u8,
    /// The message text.
    pub message: String,
    /// The log target, when the runtime has one.
    #[serde(default)]
    pub target: Option<String>,
}

/// One metric sample from the runtime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricRecord {
    /// The metric name.
    pub name: String,
    /// The sample value.
    pub value: f64,
    /// The labels, in a stable order.
    #[serde(default)]
    pub labels: Vec<(String, String)>,
}

/// A failure description, both for a request and for the connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReport {
    /// The message.
    pub message: String,
    /// Whether the runtime considers the connection unusable after this.
    #[serde(default)]
    pub fatal: bool,
}

impl Json for Hello {}
impl Json for HelloAck {}
impl Json for RequestHead {}
impl Json for ResponseHead {}
impl Json for RequestEnd {}
impl Json for Control {}
impl Json for LogRecord {}
impl Json for MetricRecord {}
impl Json for ErrorReport {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_head_without_a_body_length_round_trips_as_absent() {
        let head = RequestHead {
            method: "POST".into(),
            uri: "/upload".into(),
            headers: vec![("content-type".into(), "text/plain".into())],
            body_len: None,
            is_secure: false,
            remote_addr: None,
            script: None,
            mode: Some("worker".into()),
        };
        let decoded = RequestHead::decode(&head.encode().unwrap()).unwrap();
        assert_eq!(decoded, head);
        assert!(decoded.body_len.is_none());
    }

    #[test]
    fn a_zero_length_body_is_not_the_same_claim_as_a_streamed_one() {
        let empty = RequestHead {
            method: "GET".into(),
            uri: "/".into(),
            headers: Vec::new(),
            body_len: Some(0),
            is_secure: false,
            remote_addr: None,
            script: None,
            mode: None,
        };
        let decoded = RequestHead::decode(&empty.encode().unwrap()).unwrap();
        assert_eq!(decoded.body_len, Some(0));
    }

    #[test]
    fn repeated_response_headers_keep_their_order_and_multiplicity() {
        let head = ResponseHead {
            status: 200,
            headers: vec![
                ("Set-Cookie".into(), "a=1".into()),
                ("Set-Cookie".into(), "b=2".into()),
            ],
            body_len: Some(2),
        };
        let decoded = ResponseHead::decode(&head.encode().unwrap()).unwrap();
        assert_eq!(decoded.headers.len(), 2);
        assert_eq!(decoded.headers[1].1, "b=2");
    }

    #[test]
    fn a_control_instruction_names_itself() {
        let encoded = Control::Drain { deadline_ms: 500 }.encode().unwrap();
        let decoded = Control::decode(&encoded).unwrap();
        assert_eq!(decoded, Control::Drain { deadline_ms: 500 });
    }

    #[test]
    fn an_end_without_keep_alive_defaults_to_keeping_the_connection() {
        let decoded = RequestEnd::decode(b"{}").unwrap();
        assert!(decoded.keep_alive);
    }
}
