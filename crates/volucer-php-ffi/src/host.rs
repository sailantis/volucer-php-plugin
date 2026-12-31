//! The isolated host: a process that serves PHP over the language protocol.
//!
//! # When this exists, and why it is a fallback rather than the default
//!
//! The direct module is the fast path — a request costs a function call because PHP runs in the host's
//! own address space. It is also, by construction, **not crash isolated**: a fault in a native
//! extension takes the whole process down. That is the `mod_php` shape, and the measured numbers say
//! so.
//!
//! This binary is the other trade. PHP runs in *its* address space, Volucer reaches it over a socket,
//! and a fault costs one worker rather than the server. It costs exactly one process hop, which is
//! the number to weigh against the isolation.
//!
//! # What is shared with the fast path
//!
//! The engine, the SAPI shim and the request lifecycle — everything from `volucer-php-ffi` — is the
//! same code. Only the transport differs. That is deliberate: two implementations of "run a PHP
//! request" would drift, and the one that drifted would be the one nobody exercises.
//!
//! # The protocol, not a bespoke one
//!
//! `volucer-language-protocol` already defines the framing, the handshake, checksums, streaming and
//! telemetry, and its runtime half is what this speaks. Speaking it means Volucer's existing
//! `isolated_host` path works, which is the whole point of a fallback that can be selected by
//! configuration rather than by swapping binaries.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;

use crate::{header_value, server_header_name, split_uri, Engine, Request, Response};
use volucer_language_protocol::{HelloAck, Inbound, ProtocolError, RequestEnd, RuntimeChannel};

/// How one connection behaves.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// PHP ini lines, applied before the engine starts. `PHP_INI_SYSTEM` directives such as
    /// `extension_dir` only take effect here.
    pub ini: String,
    /// The script to run when a request does not name one.
    pub script: Option<PathBuf>,
    /// Wall-clock budget per request, in seconds. `None` is PHP's own `max_execution_time`.
    pub timeout: Option<u64>,
}

/// The identity this host reports in the handshake.
///
/// Built from the running engine rather than from the package manifest: the manifest is what a
/// *package* claims, and this process is answering with what it actually loaded. If the two disagree,
/// the client is better served by the truth.
#[must_use]
pub fn hello_ack(engine_modes: &[&str]) -> HelloAck {
    HelloAck {
        // Overwritten by `RuntimeChannel::accept` with the version this build speaks.
        protocol_version: 0,
        runtime: "volucer-php-host".to_string(),
        language: "php".to_string(),
        language_version: Engine::version(),
        no_checksum: false,
        plugin_abi: abi_number(1, 0),
        modes: engine_modes
            .iter()
            .map(|mode| (*mode).to_string())
            .collect(),
        capabilities: Vec::new(),
    }
}

/// The `MMmmmmmm` encoding the protocol uses for ABI numbers.
fn abi_number(major: u32, minor: u32) -> u32 {
    major * 1_000_000 + minor
}

/// Serve one connection until the client closes it.
///
/// The engine is already running and `thread` is the attached thread: this function does no lifecycle
/// of its own, so a caller can decide where the engine starts and stops (the binary does it once per
/// process; a test does it per case).
///
/// # Why `keep_alive` is honoured precisely
///
/// The protocol says the *runtime* decides, per request, whether the connection survives. A host that
/// always said "keep alive" would serve a request whose lane is about to be recycled, and the client
/// would then find the connection gone after committing to it. So a bailout or a timeout — the two
/// outcomes after which the engine's executor state is suspect — end the connection.
///
/// # Errors
///
/// Any I/O or framing failure. A clean close is not an error: it is how a client says stop.
pub fn serve<R: Read, W: Write>(
    reader: R,
    writer: W,
    thread: &crate::Thread,
    config: &Config,
) -> std::io::Result<()> {
    let mut channel = RuntimeChannel::new(reader, writer);
    // The handshake is the one failure that cannot be reported per request: there is no request yet,
    // and a client that cannot agree on the protocol must not be offered a request loop. A peer that
    // closes before saying anything (a readiness probe, or a client that gave up) is a clean close.
    if let Err(err) = channel.accept(&hello_ack(&["per_request"])) {
        if matches!(err, ProtocolError::Closed(_)) {
            return Ok(());
        }
        return Err(std::io::Error::other(format!("handshake: {err}")));
    }

    loop {
        let instruction = match channel.read_instruction() {
            Ok(Some(instruction)) => instruction,
            // A clean end of stream: the client is done with this worker.
            Ok(None) => return Ok(()),
            // A framing failure is fatal to the connection. A *request* failure is not, and is
            // reported per request below.
            Err(err) => return Err(std::io::Error::other(format!("read: {err}"))),
        };

        match instruction {
            Inbound::Control(control) => {
                use volucer_language_protocol::Control;
                match control {
                    // Drain and recycle are the client's way of retiring this worker; both end the
                    // connection, and the supervisor starts another.
                    Control::Drain { .. } | Control::Recycle => return Ok(()),
                    // A metrics scrape is answered from what this process knows, which is its own
                    // liveness. Anything richer would be a guess.
                    Control::Metrics => {
                        if let Err(err) =
                            channel.fail("metrics are not collected by this host", false)
                        {
                            return Err(std::io::Error::other(format!("write: {err}")));
                        }
                    }
                }
            }

            Inbound::Request(head) => {
                // The body first: a request whose body cannot be read has no answer to give, and
                // reading it after the script ran is impossible.
                let body = match channel.read_body(head.body_len) {
                    Ok(body) => body,
                    Err(err) => return Err(std::io::Error::other(format!("body: {err}"))),
                };

                let script = head
                    .script
                    .as_deref()
                    .map(PathBuf::from)
                    .or_else(|| config.script.clone());
                let Some(script) = script else {
                    if let Err(err) = channel.fail(
                        "no script: the request names none and the host was given no default",
                        false,
                    ) {
                        return Err(std::io::Error::other(format!("write: {err}")));
                    }
                    continue;
                };

                let (uri, query) = split_uri(&head.uri);
                let cookie = header_value(&head.headers, "cookie");
                // `$_SERVER` names are `HTTP_*` (PHP's convention), while `head.headers` carries the
                // raw header names. Built once so the borrowed entries outlive the request call.
                let header_names: Vec<String> = head
                    .headers
                    .iter()
                    .map(|(name, _)| server_header_name(name))
                    .collect();
                let server = server_entries(&head, &header_names);

                let started = std::time::Instant::now();
                let response = thread.execute(
                    &script,
                    &Request {
                        method: &head.method,
                        uri,
                        query_string: query,
                        // `Content-Type` decides whether PHP parses a body at all, so an absent one
                        // is a different claim from an empty one.
                        content_type: header_value(&head.headers, "content-type"),
                        cookie,
                        body: &body,
                        server,
                        timeout: config.timeout,
                    },
                );

                let response = match response {
                    Ok(response) => response,
                    // The engine could not start the request at all: no response exists, so this is
                    // reported as a failed request rather than as an empty one.
                    Err(err) => {
                        if let Err(write_err) = channel.fail(&err.to_string(), false) {
                            return Err(std::io::Error::other(format!("write: {write_err}")));
                        }
                        continue;
                    }
                };

                let end = request_end(&response, started.elapsed().as_micros() as u64);
                let keep_alive = end.keep_alive;
                // PHP's log lines for this request are telemetry, not part of the answer, but losing
                // them loses the only diagnostic a client has for a 500 that looks like a 200. Sent
                // before the answer so the client reads them as part of this request, before `END`.
                if !response.log.is_empty() {
                    let _ = channel.log(&response.log);
                }
                if let Err(err) = channel.respond(
                    response.status,
                    response.headers.clone(),
                    &response.body,
                    &end,
                ) {
                    return Err(std::io::Error::other(format!("write: {err}")));
                }
                if !keep_alive {
                    return Ok(());
                }
            }
        }
    }
}

/// Whether this response leaves the lane usable.
///
/// A bailout and a timeout are the two outcomes after which the engine's executor state is suspect.
/// Saying "keep alive" there would promise the client a worker that cannot serve the next request.
fn can_continue(response: &Response) -> bool {
    response.outcome.body_is_trustworthy() && !response.had_fatal
}

fn request_end(response: &Response, duration_us: u64) -> RequestEnd {
    RequestEnd {
        app_status: i32::from(response.status),
        duration_us,
        // Not collected by this host: PHP reports `memory_get_peak_usage` through the script, and
        // inventing a number here would be worse than an absent one.
        peak_memory_bytes: 0,
        keep_alive: can_continue(response),
    }
}

/// The `$_SERVER` entries a request implies, plus whatever the client sent.
///
/// The client's own headers go in under PHP's `HTTP_*` names (and `CONTENT_TYPE` /
/// `CONTENT_LENGTH`), which is what makes an application read the same variables through the host
/// as through the module. Only the ones PHP builds from the request line and the connection are
/// added here, because those are the host's to know.
fn server_entries<'a>(
    head: &'a volucer_language_protocol::RequestHead,
    header_names: &'a [String],
) -> Vec<(&'a str, &'a str)> {
    let mut entries: Vec<(&str, &str)> = Vec::with_capacity(head.headers.len() + 5);
    entries.push(("REQUEST_METHOD", head.method.as_str()));
    entries.push(("REQUEST_URI", head.uri.as_str()));
    entries.push(("SERVER_PROTOCOL", "HTTP/1.1"));
    if head.is_secure {
        entries.push(("HTTPS", "on"));
    }
    if let Some(remote) = head.remote_addr.as_deref() {
        entries.push(("REMOTE_ADDR", remote));
    }
    entries.extend(
        head.headers
            .iter()
            .zip(header_names)
            .map(|((_, value), name)| (name.as_str(), value.as_str())),
    );
    entries
}

/// Accept connections for the process's life.
///
/// One engine per process, so this is called once. Connections are served **serially**: a second
/// client waits for the first to finish, which is the honest behaviour for a worker whose engine is
/// single-threaded per request — and the supervisor's answer to needing more concurrency is more
/// processes, not more connections here.
///
/// A readiness line is printed to stdout before the first `accept`, so a supervisor can wait for it
/// rather than sleeping and hoping.
///
/// # Errors
///
/// Any failure to bind or to start the engine.
pub fn listen(address: &str, config: &Config) -> std::io::Result<()> {
    let listener = TcpListener::bind(address)?;
    let local = listener.local_addr()?;
    // Start the engine BEFORE announcing readiness: a supervisor waits for `ready` rather than for
    // the port, and a line printed before a failing engine start would announce a worker that
    // cannot serve a single request.
    let engine = Engine::start().map_err(|err| std::io::Error::other(err.to_string()))?;
    // Attached once, for the process's life, and used by every connection. PHP's own contract is
    // that a thread registers once and serves many requests; re-attaching per connection would be
    // correct but would also discard the request-scoped state PHP keeps for a warm lane.
    let thread = engine
        .attach()
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    println!("volucer-php-host listening on {local}");
    println!("php {}", Engine::version());
    println!("ready");
    use std::io::Write as _;
    std::io::stdout().flush()?;

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            // A signal during accept is not a failure, and neither is a connection the peer
            // dropped before we looked at it.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        };
        // One connection's failure must not take the host down: the supervisor dials a fresh
        // connection for the next request, and a probe that hung up is an ordinary event.
        if let Err(err) = serve_stream(&stream, &thread, config) {
            eprintln!("volucer-php-host: connection ended: {err}");
        }
    }
    drop(thread);
    engine.stop();
    Ok(())
}

/// Serve one accepted socket.
fn serve_stream(
    stream: &TcpStream,
    thread: &crate::Thread,
    config: &Config,
) -> std::io::Result<()> {
    // No Nagle: this is request/response over loopback, where the extra latency is pure cost.
    stream.set_nodelay(true)?;
    let reader = stream.try_clone()?;
    let writer = stream.try_clone()?;
    serve(reader, writer, thread, config)
}
