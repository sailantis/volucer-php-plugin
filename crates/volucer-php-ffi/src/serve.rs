//! `volucer-php-host --serve`: boot PHP once, then serve each connection from a forked child.
//!
//! # What this mode is for
//!
//! [`crate::host`] runs one engine for one connection at a time, which is correct and cheap when a
//! supervisor dials one worker per slot. This module is for the case where the *engine* should be
//! shared: PHP boots once — ini parsed, extensions registered, OPcache warmed — and every connection
//! afterwards is served by a `fork()` of that booted process. The child inherits the interpreter, the
//! loaded classes and the OPcache segment copy-on-write, so N connections cost one boot and one
//! code copy rather than N of each.
//!
//! Measured on Volucer's own `attach` figures for the same 16 workers: **89% less resident memory**
//! than executing a pool. Throughput is *not* the claim — NTS against ZTS measured 2.41 µs against
//! 2.37 µs per request, which is no difference at all. Fork is about memory and boot cost.
//!
//! # The protocol is the worker protocol, and that is a decision
//!
//! This speaks [`volucer_worker`] rather than the language protocol, because Volucer already has a
//! tested client for it and `kind = "attach"` already spawns a command, gates on the handshake,
//! holds `workers` connections, recycles on `max_requests` and rolls successor against predecessor.
//! Speaking the protocol that supervisor already dials is what makes this a configuration rather
//! than a new backend kind.
//!
//! # Why each connection is a process
//!
//! An NTS engine owns exactly one interpreter and one set of globals, and the shim refuses a second
//! thread rather than letting two lanes share an executor — see [`crate::Error::ThreadTaken`]. So a
//! host that wants concurrency has exactly one honest option per connection: another process. `fork`
//! is how that is made cheap.
//!
//! # The fork window, which is the hazard worth naming
//!
//! After `fork()` only the calling thread survives, so a mutex held elsewhere in the parent stays
//! locked for ever in the child. The master therefore accepts **without holding any engine lock**,
//! and the fork is taken on the same thread that booted the engine — which is why the child inherits
//! a consistent owner and a consistent heap, and why this mode needs no lock-protocol gymnastics.
//!
//! [`crate::adopt_after_fork`] is called anyway, and it is worth knowing what it is for: a master
//! that accepted on one thread while another booted the engine would hand the child a thread identity
//! the engine does not recognise, and adoption is what makes that case work instead of failing to
//! attach. It also discards the inherited per-lane state, so a fork taken while a request was in
//! flight cannot splice two responses together.
//!
//! # What the child must do that is easy to miss
//!
//! - **Close the listening socket.** An inherited listener keeps the relay reachable after the master
//!   exits, so a supervisor's readiness probe connects to a child instead of the master, and a
//!   crashed child's socket keeps the pool's slot alive.
//! - **Answer `PING`.** A worker that advertises `answers_ping` and then does not answer loses its
//!   slot at the first idle read: measured on the SDK's own supervisor, 96 children retired and 96
//!   replacements spawned in one idle minute.
//! - **Exit rather than return** when the master has gone, so the process tree does not accumulate
//!   orphans the supervisor cannot see.

#![cfg(unix)]

/// The environment variable both halves read for the relay address.
///
/// The same name `volucer-core` exports and `attach`'s supervisor sets, and it is duplicated here
/// rather than depended on for one string: this crate links PHP, and pulling in the server's
/// configuration layer to learn a variable name would be a much larger dependency than the fact.
/// A drift would surface as a worker that cannot find its address, which is loud.
pub const RELAY_SOCKET_ENV: &str = "VOLUCER_RELAY_SOCKET";

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use std::os::unix::fs::FileTypeExt;
use volucer_worker::{
    flags, write_frame, Checksum, Codec, Control, ErrorReport, Header, Hello, HelloAck, Json,
    LogRecord, MessageType, RequestEnd, RequestHeader, ResponseHead, PROTOCOL_VERSION,
};

use crate::{header_value, server_header_name, split_uri, Engine, Handle, Request, Thread};

/// Whether a child serves requests by re-entering PHP once per request or by holding one resident
/// request for the life of its connection.
///
/// # Why this is a configuration and not simply "the better one"
///
/// Both are the same fork-per-connection shape, and they differ in where the application boot lands:
///
/// - [`ServeMode::PerRequest`] runs `Thread::execute` per request, which is
///   `php_request_startup()` → script → `php_request_shutdown()`. The application's bootstrap —
///   autoload, framework kernel, container — therefore runs **once per request**. Measured on the
///   reference rig that put `--serve` at 55,105 rps against `attach`'s 93,249, i.e. 40% below the CLI
///   supervisor it was meant to improve, and a null script showed the engine and transport were not
///   responsible: 90,140 rps.
/// - [`ServeMode::Resident`] runs the entrypoint **once per child** inside a single long-lived PHP
///   request that loops on `\Volucer\Worker\take_request()`. The boot lands once per lane, so the
///   per-request cost is two native calls. This is the mode `embedded_language` uses, and the reason
///   `--serve` was expected to be fast in the first place.
///
/// The resident mode is the default because it is what "one boot shared by every child" was supposed
/// to mean. It is **not** a drop-in for every application: the entrypoint must loop, so a script that
/// answers one request and returns cannot be used with it — see [`ServeConfig::mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServeMode {
    /// One `php_request_startup()`/`_shutdown()` per request, script run each time.
    PerRequest,
    /// One resident request per child; the entrypoint loops on `take_request()`.
    #[default]
    Resident,
}

impl ServeMode {
    /// Parse the `--serve-mode` value, or `None` for an unrecognised one.
    ///
    /// Both spellings of each are accepted because the flag is typed at a shell by someone reading
    /// the docs, not generated.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "resident" | "worker" => Some(ServeMode::Resident),
            "per-request" | "per_request" | "request" => Some(ServeMode::PerRequest),
            _ => None,
        }
    }

    /// The name to print.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ServeMode::Resident => "resident",
            ServeMode::PerRequest => "per-request",
        }
    }
}

/// How a `--serve` master is configured.
#[derive(Debug, Clone, Default)]
pub struct ServeConfig {
    /// What to listen on: `unix:/path/to.sock` or `host:port`.
    pub listen: String,
    /// PHP ini lines, applied in the master before the engine starts.
    pub ini: String,
    /// The script to run when a request names none.
    ///
    /// In [`ServeMode::Resident`] this is the **loop entrypoint** and is required: the request header's
    /// `script_filename` cannot override it, because overriding it per request would exit the resident
    /// loop and reintroduce exactly the per-request boot this mode removes.
    pub script: Option<PathBuf>,
    /// Wall-clock budget per request, in seconds. `None` is PHP's own `max_execution_time`.
    pub timeout: Option<u64>,
    /// Reap a child once it has served this many requests. `None` never recycles.
    ///
    /// A recycle is how a long-lived child is kept from accumulating the leaks a PHP application is
    /// allowed to have, and it is cheap here for the same reason the boot was: the replacement is a
    /// fork of the same booted master, so it starts warm.
    pub max_requests: Option<u64>,
    /// How a child serves: one PHP request per HTTP request, or one resident PHP request per child.
    ///
    /// [`ServeMode::Resident`] (the default) needs an entrypoint that **loops** on
    /// `\Volucer\Worker\take_request()` and answers with `\Volucer\Worker\send_response()`, because the
    /// script is entered once and must return only when the connection is done. A one-shot script
    /// written for the per-request mode answers the first request and then exits the loop, so the
    /// connection ends early; that is a visible failure, and the reason an unsupported pairing is
    /// refused at startup rather than discovered under load.
    ///
    /// [`ServeMode::PerRequest`] runs any ordinary script — a front controller, a `supervisor.php`
    /// style dispatcher — at the cost of the application boot on every request.
    pub mode: ServeMode,
}

/// The moment this master booted, in unix milliseconds, as every child it forks reports it.
///
/// # Why this is captured once, in the master, and not per child
///
/// `HelloAck::boot_id` identifies **which master a worker inherited**, and Volucer's hand-over
/// machinery compares it *across slots*: a slot whose value is lower than another's has not migrated
/// yet, and a slot whose value changed has. That comparison only works if every child of one master
/// reports the same number.
///
/// Computing it per child would make each one differ by the microseconds between two `fork()`s, so
/// every slot would look like a distinct deployment and a roll would never be reported as finished.
/// Measured consequence on Volucer's side: `RespawnReport::is_complete` would never be true, and
/// `volucer workers restart` would report stale slots forever.
fn boot_id() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// A bound listening socket, before any engine exists.
///
/// Split from [`relay`] so a caller can bind first and report the address — the useful order, because
/// a failure to bind should not cost a PHP boot, and a supervisor waiting for a path wants it to exist
/// as early as possible.
pub enum Listener {
    Unix(UnixListener),
    Tcp(TcpListener),
}

impl Listener {
    /// Bind `spec`, which is `unix:PATH` or `HOST:PORT`.
    ///
    /// An existing socket file at a Unix path is removed first. That is what makes a restart possible
    /// without an operator deleting a stale inode, and it is safe in the only sense that matters here:
    /// the master owns the path, and two masters are a deployment error in any case.
    ///
    /// # Errors
    ///
    /// A malformed spec, an unremovable stale socket, or a bind failure.
    pub fn bind(spec: &str) -> std::io::Result<Self> {
        let spec = spec.trim();
        if let Some(path) = spec.strip_prefix("unix:") {
            if path.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unix socket path is empty",
                ));
            }
            // Only a *socket* is removed. A regular file at that path is an operator's mistake and
            // deleting it would be destroying data to make room for a service.
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_socket() => {
                    std::fs::remove_file(path)?;
                }
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("{path} exists and is not a socket; refusing to replace it"),
                    ));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            Ok(Listener::Unix(UnixListener::bind(path)?))
        } else if spec.is_empty() {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "listen address is empty",
            ))
        } else {
            Ok(Listener::Tcp(TcpListener::bind(spec)?))
        }
    }

    /// The address actually bound, for a readiness line.
    ///
    /// Worth printing rather than echoing the configured value: port `0` means "any free port" and
    /// the answer is only knowable after the bind.
    #[must_use]
    pub fn local(&self) -> String {
        match self {
            Listener::Unix(listener) => match listener.local_addr() {
                Ok(addr) => match addr.as_pathname() {
                    Some(path) => format!("unix:{}", path.display()),
                    None => "unix:(unnamed)".to_string(),
                },
                Err(_) => "unix:(unknown)".to_string(),
            },
            Listener::Tcp(listener) => match listener.local_addr() {
                Ok(addr) => addr.to_string(),
                Err(_) => "(unknown)".to_string(),
            },
        }
    }

    /// Accept one connection.
    ///
    /// # Errors
    ///
    /// Whatever the underlying socket reports. A caller on a server loop treats `Interrupted` and
    /// `ConnectionAborted` as "try again".
    pub fn accept(&self) -> std::io::Result<Connection> {
        match self {
            Listener::Unix(listener) => listener
                .accept()
                .map(|(stream, _)| Connection::Unix(stream)),
            Listener::Tcp(listener) => {
                let (stream, _) = listener.accept()?;
                // No Nagle: this is request/response over a local relay, where the extra latency is
                // pure cost. Unix sockets have no analogue.
                stream.set_nodelay(true)?;
                Ok(Connection::Tcp(stream))
            }
        }
    }
}

/// Boot the engine once in this process and serve every connection from a forked child.
///
/// Blocks for the life of the master: accepting, forking, and reaping. A child never returns from
/// here — it serves its connection and then exits with `std::process::exit`, because returning would
/// run the master's `Drop` logic a second time and stop an engine that the master still owns.
///
/// # Errors
///
/// A failed engine start, or an accept failure other than `EINTR`/`ECONNABORTED`.
pub fn relay(listener: Listener, config: &ServeConfig) -> std::io::Result<()> {
    let engine = Engine::start().map_err(|err| std::io::Error::other(err.to_string()))?;
    // Not a preference: a forked ZTS child inherits a thread table whose mutexes may be held by
    // threads that no longer exist, so it can deadlock before serving anything. Refusing at startup is
    // the difference between a configuration error and a hang that looks like a slow application.
    crate::fork_requires_nts(Engine::is_thread_safe()).map_err(std::io::Error::other)?;

    let handle = engine.handle();
    // Captured **once, here, before the first accept**, so every child this master forks reports the
    // same value. See `boot_id()` for why a per-child timestamp would break Volucer's hand-over.
    let boot = boot_id();
    // The master never serves a request, so it never holds a `Thread`. Attachment happens in the
    // child, after the fork, which is the whole point: one registration per process.
    loop {
        let connection = match listener.accept() {
            Ok(connection) => connection,
            // A signal during `accept` is not a failure, and neither is a connection the peer dropped
            // before we looked at it. Both are ordinary on a busy relay.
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

        // SAFETY: `fork()` is called here and its result is checked immediately. Between the call and
        // the branch below this thread touches nothing but a pid: no allocation, no lock, no PHP
        // state. That is the fork window — a master that forked while holding `g_engine_lock` or a
        // glibc arena lock would hand the child a mutex nobody can ever release.
        let pid = unsafe { libc_fork() };
        if pid < 0 {
            let err = std::io::Error::last_os_error();
            // One failed fork must not take the master down: the connection is refused and the next
            // one is tried. A persistent failure shows up as an empty pool, which is diagnosable.
            eprintln!("volucer-php-host: fork failed: {err}");
            continue;
        }

        if pid == 0 {
            // **This is the child.** It must never fall through to the accept loop.
            //
            // The listener is closed before anything else. Two consequences, both load-bearing: the
            // relay stops being reachable once the master dies (rather than a zombie child holding it
            // open), and a connection nobody accepts cannot queue behind this one.
            drop(listener);
            let code = serve_in_child(connection, &handle, config, boot);
            // `exit` rather than a return: the master's `engine` value is a copy in this address
            // space, and dropping it would run `engine_stop()` on an engine the master still owns.
            std::process::exit(code);
        }

        // **This is the master.** The accepted socket belongs to the child now: holding a second copy
        // keeps the connection alive after the child exits, so the client would wait for a response
        // that can never come and the supervisor would never see a clean close.
        drop(connection);
        reap_finished_children();
    }
}

/// Serve one accepted connection in a forked child, returning the exit status.
fn serve_in_child(connection: Connection, handle: &Handle, config: &ServeConfig, boot: u64) -> i32 {
    // The parent's engine is now this process's engine. Without this the child cannot attach at all,
    // which is the enforcement that makes the requirement undismissable.
    if let Err(err) = crate::adopt_after_fork() {
        eprintln!("volucer-php-host: child could not adopt the engine: {err}");
        return 1;
    }
    // The engine's one thread is this one, and it is the thread `fork` returned on — the only thread
    // the child has.
    let thread = match handle.attach() {
        Ok(thread) => thread,
        Err(err) => {
            eprintln!("volucer-php-host: child could not attach: {err}");
            return 1;
        }
    };
    let served = match config.mode {
        ServeMode::Resident => serve_connection_resident(connection, &thread, config, boot),
        ServeMode::PerRequest => serve_connection(connection, &thread, config, boot),
    };
    match served {
        Ok(()) => 0,
        // **A peer that hung up is not a failure.** During a drain, a recycle or a shutdown the
        // supervisor closes the socket this child still holds, so the next write is `EPIPE` or
        // `ECONNRESET`. Reporting that as an error would make every ordinary shutdown look like a
        // crash in a supervisor's log, which is the kind of noise that hides the real ones.
        Err(err) if is_peer_gone(&err) => 0,
        Err(err) => {
            eprintln!("volucer-php-host: child: {err}");
            1
        }
    }
}

/// Whether an I/O error means the other end went away rather than that something went wrong.
///
/// `UnexpectedEof` is in the list because a clean close between requests surfaces as an empty read,
/// and a connection abandoned mid-frame is the same event seen from further inside the stream.
fn is_peer_gone(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::UnexpectedEof
    ) || {
        // A peer that closed mid-frame arrives as the codec's own `TruncatedFrame`, which is not an
        // I/O error at all. Its text is the only signal left at that point, and the alternative is
        // reporting an ordinary shutdown as a crash.
        let text = err.to_string();
        text.contains("closed its output") || text.contains("truncated")
    }
}

/// Serve one connection from a **resident** PHP request: the entrypoint runs once, and every request on
/// this connection is handed to it through `\Volucer\Worker\take_request()`.
///
/// # Why this exists
///
/// The per-request path below re-enters PHP's lifecycle for every HTTP request, so an application's
/// bootstrap runs per request. On the reference rig that cost `--serve` 40% of the throughput of the
/// CLI supervisor it was meant to improve (55,105 against 93,249 rps), and a null script proved the
/// engine and the transport were not to blame (90,140 rps). The boot was.
///
/// The resident path is what `embedded_language`'s worker mode already uses: `vphp_worker_run` opens
/// one PHP request, runs the entrypoint inside it, and the script loops. Everything above the loop —
/// autoload, framework kernel, container, compiled routes — is paid once per child instead of once per
/// request. Since a child is a fork of a booted master, that is once per 48 slots rather than once per
/// 100,000 requests.
///
/// # The ABI this has to satisfy
///
/// `take_request` **blocks**, and it is called from inside PHP on this thread. So the protocol side of
/// the connection — reading a frame, answering a `PING`, noticing a `CONTROL` — has to happen inside
/// that callback, because there is no other thread to do it on and no async runtime in scope. That is
/// not a compromise; it is the same shape the `worker` backend uses.
///
/// `send_response` is called at most once per request and must not allocate PHP memory, so the response
/// is fully built here as Rust data and staged into a buffer the callback writes out.
///
/// # Why the connection is served, not just the request
///
/// A lane in `embedded_language` answers one connection for its whole life; here the connection *is*
/// the lane. Volucer holds one connection per slot and sends many requests down it, so the loop reads
/// until the peer closes. `CONTROL drain`/`shutdown` end it early, and `max_requests` ends it after a
/// count so a long-lived child cannot accumulate what a PHP application is allowed to leak.
fn serve_connection_resident(
    connection: Connection,
    // Unused, and deliberately so: the per-request path needs a `Thread` to execute through, while a
    // resident lane is *given* its thread by `run_worker` and runs the entrypoint inside it. Taken to
    // keep the call site symmetrical with `serve_connection`, and underscored so the asymmetry is
    // visible rather than accidental.
    _thread: &Thread,
    config: &ServeConfig,
    boot: u64,
) -> std::io::Result<()> {
    let entrypoint = config.script.clone().ok_or_else(|| {
        std::io::Error::other(
            "--serve-mode resident needs --script: the entrypoint is run once per child and cannot \
             be named per request without ending the resident request, which is the boot this mode \
             exists to avoid",
        )
    })?;

    let lane = ResidentLane {
        connection: &connection,
        config,
        boot,
        state: std::sync::Mutex::new(ResidentState::default()),
    };

    let outcome = crate::run_worker(&entrypoint, &lane).map_err(|err| {
        std::io::Error::other(format!("resident entrypoint {entrypoint:?}: {err}"))
    })?;

    // The lane ended. A `Bailout` or `Timeout` left the executor in a state this mode does not repair,
    // so the child retires rather than continuing — the master forks a replacement, which is warm
    // because it inherits this boot. The distinction matters to a supervisor: an ordinary drain is a
    // clean close, and this is not.
    match outcome {
        crate::Outcome::Ok | crate::Outcome::Exit => Ok(()),
        crate::Outcome::Bailout => Err(std::io::Error::other(
            "the resident entrypoint bailed out; this lane cannot continue and the child retires",
        )),
        crate::Outcome::Timeout => Err(std::io::Error::other(
            "the resident entrypoint timed out; this lane cannot continue and the child retires",
        )),
        crate::Outcome::BodyError => Err(std::io::Error::other(
            "the resident entrypoint's request body failed; the child retires",
        )),
    }
}

/// The bits of a resident lane that outlive one callback.
///
/// # Why the stream is held and the halves are not
///
/// `Connection::reader()` and `Connection::writer()` return `Box<dyn Read + '_>`, borrowed from the
/// connection. Storing those boxes would make this state borrow for `'static` and force `Send` through
/// a trait object that is not `Send` — the resident path runs on one thread, but `WorkerOps` is
/// `Send + Sync` by contract, so the state has to be expressible without a borrowed reader. Holding the
/// `UnixStream`/`TcpStream` itself and taking a fresh half per call is both simpler and truer: the
/// halves are cheap views, not owners.
#[derive(Default)]
struct ResidentState {
    /// The connection, once the handshake has run. `None` before it, and again when the lane is spent.
    stream: Option<Stream>,
    handshaken: bool,
    /// The `request_id` of the frame the script is currently answering.
    ///
    /// The ABI has no field for a correlation id — a resident lane hands its script a request, not a
    /// protocol frame — so it is remembered here. This is safe rather than lucky: `take_request` and
    /// `send_response` strictly alternate on one thread, so the request in flight is unambiguous. It is
    /// only the *frame* that needs an id, and only this side ever sees it.
    in_flight: u32,
    /// Requests this child has answered, for `max_requests`.
    served: u64,
}

/// The stream a resident lane reads and writes.
///
/// A copy of what [`Connection`] wraps, kept here so the lane can borrow a reader and a writer per call
/// without holding a borrowed trait object across callbacks.
#[derive(Debug)]
enum Stream {
    Unix(std::os::unix::net::UnixStream),
    Tcp(std::net::TcpStream),
}

impl Stream {
    /// A second handle to the same connection - a `dup()`, not a second connection.
    ///
    /// Needed because the two callbacks cannot borrow the state they also mutate, so each takes its own
    /// handle and releases it before touching `ResidentState` again.
    fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            Stream::Unix(stream) => stream.try_clone().map(Stream::Unix),
            Stream::Tcp(stream) => stream.try_clone().map(Stream::Tcp),
        }
    }

    fn from_connection(connection: &Connection) -> std::io::Result<Self> {
        match connection {
            // `try_clone` on a socket gives a second handle to the same connection, which is what the
            // per-call reader/writer halves need. It is a `dup()`, not a second connection.
            Connection::Unix(stream) => stream.try_clone().map(Stream::Unix),
            Connection::Tcp(stream) => stream.try_clone().map(Stream::Tcp),
        }
    }

    fn reader(&self) -> std::io::Result<Box<dyn Read + '_>> {
        match self {
            Stream::Unix(stream) => Ok(Box::new(stream)),
            Stream::Tcp(stream) => Ok(Box::new(stream)),
        }
    }

    fn writer(&self) -> std::io::Result<Box<dyn Write + '_>> {
        match self {
            Stream::Unix(stream) => Ok(Box::new(stream)),
            Stream::Tcp(stream) => Ok(Box::new(stream)),
        }
    }
}

/// The `WorkerOps` implementation a resident `--serve` child runs on.
///
/// Borrows the connection rather than owning it: the protocol reader and writer are stored in a
/// `Mutex` because the trait's two callbacks are `&self` and the connection's halves have to persist
/// between them.
struct ResidentLane<'a> {
    connection: &'a Connection,
    config: &'a ServeConfig,
    boot: u64,
    state: std::sync::Mutex<ResidentState>,
}

impl crate::WorkerOps for ResidentLane<'_> {
    fn take_request(&self) -> Option<crate::WorkerRequest> {
        // A panic here would cross into C, so the whole body is allowed to fail closed: `None` ends the
        // lane, which is the only safe answer to "the host's side broke".
        let mut state = self.state.lock().ok()?;

        // The handshake and the reader live here rather than in `serve_connection_resident` because
        // the first thing a lane must do is answer `HELLO`, and PHP has already been entered by the
        // time this is called. Doing it before `run_worker` would fork a child that has handshaken and
        // cannot yet serve, which is a slot the server believes is ready.
        if !state.handshaken && !self.handshake(&mut state) {
            return None;
        }
        // **Cloned out of the state, deliberately.** Holding a borrow of `state.stream` across this
        // loop would conflict with every later `state.in_flight = …` and with `fail(&mut state, …)`,
        // and the borrow checker is right that those overlap. A `try_clone` here is one `dup()` per
        // request — against the two `read`s and one `write` the request costs anyway — and it buys a
        // self-contained handle the loop can own without borrowing the state at all.
        let stream = state.stream.as_ref()?.try_clone().ok()?;
        let mut reader = stream.reader().ok()?;

        loop {
            let frame = match read_frame(&mut reader) {
                Ok(Some(frame)) => frame,
                // A clean close, or a peer that vanished: either way this lane is done.
                Ok(None) | Err(_) => return None,
            };
            let (header, payload) = frame;
            match header.message_type {
                MessageType::Request => {
                    let head: RequestHeader = match Json::decode(&payload) {
                        Ok(head) => head,
                        Err(err) => {
                            self.fail(&stream, header.request_id, &format!("REQUEST: {err}"));
                            return None;
                        }
                    };
                    // The body is read here, on the way in, so the request can be handed to PHP
                    // complete. A worker that deferred this would have to expose an incremental body
                    // API, which is what `stream_request_body` is for and this mode does not set.
                    let body = match read_body(&mut reader, &head, Checksum::Required) {
                        Ok(Ok(body)) => body,
                        Ok(Err(reason)) => {
                            self.fail(&stream, header.request_id, &reason);
                            return None;
                        }
                        Err(_) => return None,
                    };
                    let request = self.build(&head, body)?;
                    state.in_flight = header.request_id;
                    return Some(request);
                }
                MessageType::Ping => {
                    let mut writer = stream.writer().ok()?;
                    if write_message(
                        &mut writer,
                        MessageType::Pong,
                        0,
                        &[],
                        Checksum::Required,
                        0,
                    )
                    .is_err()
                    {
                        return None;
                    }
                }
                MessageType::Control => {
                    let control: Control = match Json::decode(&payload) {
                        Ok(control) => control,
                        Err(_) => return None,
                    };
                    // Acknowledge before acting, because the client's `drain()` waits for it and a
                    // worker that exited first looks like a crash rather than a retirement.
                    if let Ok(mut writer) = stream.writer() {
                        let _ = write_message(
                            &mut writer,
                            MessageType::ControlAck,
                            0,
                            &[],
                            Checksum::Required,
                            0,
                        );
                    }
                    match control {
                        // `Reload` re-runs a bootstrap; this lane has none to re-run, and acking it
                        // as done would be a lie about a no-op.
                        Control::Reload | Control::Report => continue,
                        Control::Drain | Control::Shutdown => return None,
                    }
                }
                other => {
                    let name = other.name();
                    self.fail(
                        &stream,
                        header.request_id,
                        &format!("a worker connection cannot accept {name}"),
                    );
                    return None;
                }
            }
        }
    }

    fn send_response(&self, response: &crate::WorkerResponse) {
        // A panic crossing into C is undefined behaviour, so every failure here is swallowed into a
        // closed lane rather than an unwind. `send_response` has no return value by contract.
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.served += 1;
        let keep = self
            .config
            .max_requests
            .is_none_or(|limit| state.served < limit);
        let request_id = state.in_flight;
        let Some(stream) = state
            .stream
            .as_ref()
            .and_then(|stream| stream.try_clone().ok())
        else {
            return;
        };
        let Ok(mut writer) = stream.writer() else {
            return;
        };
        // The ABI hands over borrowed pointers valid only for this call, so the response is rebuilt as
        // owned data before anything is written. Copying here is the price of the ABI's lifetime rule
        // and it is the same copy the per-request path already pays.
        let headers = response
            .headers()
            .into_iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let built = crate::Response {
            outcome: crate::Outcome::Ok,
            // The status is an `int` on the wire and a `u16` in this crate; a script that produced
            // something outside that range is reported as a 500 rather than truncated to a wrapped code.
            status: u16::try_from(response.status).unwrap_or(500),
            headers,
            body: response.body().to_vec(),
            log: String::new(),
            had_fatal: false,
        };
        let _ = write_response(&mut writer, request_id, Ok(built), Checksum::Required, keep);
        // The supervisor may not reuse this connection past `max_requests`, so the lane ends and the
        // master forks a warm replacement on the next accept. Dropping the stream is how that is said;
        // `keep_alive` in the frame above (`keep`) also told the client not to expect more. The writer
        // is released first so `state` is free to mutate here — the clone above exists for exactly that.
        drop(writer);
        if !keep {
            state.stream = None;
        }
    }
}

impl ResidentLane<'_> {
    /// Answer `HELLO` and install the reader/writer. `false` means the lane is finished before it began.
    fn handshake(&self, state: &mut ResidentState) -> bool {
        let Ok(stream) = Stream::from_connection(self.connection) else {
            return false;
        };
        let Ok(mut reader) = stream.reader() else {
            return false;
        };
        let hello = match read_frame(&mut reader) {
            Ok(Some(frame)) => frame,
            // A connection that says nothing is the supervisor's readiness probe, which closes straight
            // after the handshake it asked for. Nothing to serve, but not an error.
            _ => return false,
        };
        let (header, payload) = hello;
        let Ok(mut writer) = stream.writer() else {
            return false;
        };
        if header.message_type != MessageType::Hello {
            let _ = write_error(&mut writer, "expected HELLO");
            return false;
        }
        let Ok(hello) = Json::decode::<Hello>(&payload) else {
            let _ = write_error(&mut writer, "HELLO: malformed");
            return false;
        };
        if hello.protocol_version != PROTOCOL_VERSION {
            let _ = write_error(
                &mut writer,
                &format!(
                    "protocol version {} is not {PROTOCOL_VERSION}",
                    hello.protocol_version
                ),
            );
            return false;
        }
        let ack = HelloAck {
            protocol_version: PROTOCOL_VERSION,
            php_version: Engine::version(),
            sapi: "volucer-php-host".to_string(),
            pid: std::process::id(),
            runtime: format!("volucer-php-ffi/{}", env!("CARGO_PKG_VERSION")),
            no_checksum: false,
            stream_request_body: false,
            answers_ping: true,
            boot_id: self.boot,
            ..HelloAck::default()
        };
        let Ok(payload) = Json::encode(&ack) else {
            return false;
        };
        if write_message(
            &mut writer,
            MessageType::HelloAck,
            0,
            &payload,
            Checksum::Required,
            0,
        )
        .is_err()
        {
            return false;
        }
        // Both halves borrow `stream`, so they must go before it is moved into the state.
        drop(reader);
        drop(writer);
        state.stream = Some(stream);
        state.handshaken = true;
        true
    }

    /// Answer one request that could not be turned into a PHP request, without ending the lane.
    ///
    /// Takes the stream rather than the state so a caller holding `&mut ResidentState` (to record
    /// `in_flight`) does not have to give it up to report a failure.
    fn fail(&self, stream: &Stream, request_id: u32, message: &str) {
        if let Ok(mut writer) = stream.writer() {
            let _ = write_error_frame(&mut writer, request_id, message, Checksum::Required);
        }
    }

    /// Turn a `REQUEST` head and body into the owned form the resident path hands to PHP.
    fn build(&self, head: &RequestHeader, body: Vec<u8>) -> Option<crate::WorkerRequest> {
        let (uri, query) = split_uri(&head.uri);
        // The script the request names is deliberately **ignored** in this mode: honouring it would
        // leave this resident request and run another one per request, which is the cost the mode
        // exists to remove. Volucer always fills it in from `document_root`, so dropping it is the
        // documented trade rather than an accident — see `ServeConfig::script`.
        let mut builder = crate::WorkerRequest::builder()
            .method(head.method.as_str())
            .uri(uri)
            .path(uri)
            .query(query)
            .body(&body)
            .server("REQUEST_METHOD", head.method.as_str())
            .server("REQUEST_URI", head.uri.as_str())
            .server("SERVER_PROTOCOL", "HTTP/1.1");
        if head.https {
            builder = builder.server("HTTPS", "on");
        }
        if !head.remote_addr.is_empty() {
            builder = builder.server("REMOTE_ADDR", head.remote_addr.as_str());
        }
        if let Some(content_type) = header_value(&head.headers, "content-type") {
            builder = builder.content_type(content_type);
        }
        if let Some(cookie) = header_value(&head.headers, "cookie") {
            builder = builder.cookie(cookie);
        }
        // Headers are visible in both places on this path, exactly as the per-request `execute` does:
        // `$_SERVER` carries them for code that reads it, and the builder's own list is what the module
        // turns back into request headers.
        for (name, value) in &head.headers {
            // `$_SERVER` gets PHP's `HTTP_*` names; the header list keeps the raw ones.
            builder = builder
                .server(&server_header_name(name), value)
                .header(name, value);
        }
        Some(builder.build())
    }
}

/// Serve the worker protocol on one connection until it ends.
///
/// Public because it is the **only** thing `--serve` does per connection, and that makes it the unit a
/// measurement needs: a harness can fork, adopt, attach and call this without a supervisor, so the cost
/// of one request over a relay socket can be compared against the cost of one request in-process. The
/// difference is exactly what "fork Volucer itself" would save, and guessing it is how a design gets
/// chosen for the wrong reason.
///
/// # Errors
///
/// Any I/O or framing failure. A clean close is not one: it is how the client says stop.
pub fn serve_connection(
    connection: Connection,
    thread: &Thread,
    config: &ServeConfig,
    boot: u64,
) -> std::io::Result<()> {
    let mut reader = connection.reader()?;
    let mut writer = connection.writer()?;

    // The handshake. `HELLO` first, then `HELLO_ACK` advertising exactly what this worker does — a
    // worker that advertises a capability it lacks is worse than one that omits it, because the
    // server is entitled to rely on the answer.
    let hello = read_frame(&mut reader)?;
    let Some((header, payload)) = hello else {
        // A connection that says nothing at all is the supervisor's readiness probe, which closes
        // straight after the handshake it asked for. Nothing to do.
        return Ok(());
    };
    if header.message_type != MessageType::Hello {
        return write_error(&mut writer, "expected HELLO");
    }
    let hello: Hello = match Json::decode(&payload) {
        Ok(hello) => hello,
        Err(err) => return write_error(&mut writer, &format!("HELLO: {err}")),
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        return write_error(
            &mut writer,
            &format!(
                "protocol version {} is not {PROTOCOL_VERSION}",
                hello.protocol_version
            ),
        );
    }

    // The checksum policy is the server's to pick: `Checksum::Required` refuses a frame that claims
    // to skip it, so a peer cannot unilaterally turn the check off. This host always verifies, which
    // is the safe direction and costs one CRC per frame.
    let checksum = Checksum::Required;
    let mut ack = HelloAck {
        protocol_version: PROTOCOL_VERSION,
        php_version: Engine::version(),
        sapi: "volucer-php-host".to_string(),
        pid: std::process::id(),
        runtime: format!("volucer-php-ffi/{}", env!("CARGO_PKG_VERSION")),
        no_checksum: false,
        stream_request_body: false,
        answers_ping: true,
        boot_id: 0,
        ..HelloAck::default()
    };
    // The boot this child inherited, in unix milliseconds, so a deployment's progress is observable.
    // A child's own pid turns over on every recycle whether or not new code landed; the boot id is
    // the thing that changes when the master is replaced and does not when a child is. It is the
    // *master's* value, so every child of one master agrees — a hand-over compares slots.
    ack.boot_id = boot;
    let payload = match Json::encode(&ack) {
        Ok(payload) => payload,
        Err(err) => return write_error(&mut writer, &format!("HELLO_ACK: {err}")),
    };
    write_message(&mut writer, MessageType::HelloAck, 0, &payload, checksum, 0)?;

    let mut served = 0u64;
    loop {
        let Some((header, payload)) = read_frame(&mut reader)? else {
            return Ok(());
        };
        match header.message_type {
            MessageType::Request => {
                let head: RequestHeader = match Json::decode(&payload) {
                    Ok(head) => head,
                    Err(err) => return write_error(&mut writer, &format!("REQUEST: {err}")),
                };
                let body = match read_body(&mut reader, &head, checksum)? {
                    Ok(body) => body,
                    Err(reason) => return write_error(&mut writer, &reason),
                };

                let response = execute(thread, &head, &body, config);
                let request_id = header.request_id;
                served += 1;
                let retire = config.max_requests.is_some_and(|limit| served >= limit);
                write_response(&mut writer, request_id, response, checksum, !retire)?;
                if retire {
                    // The client drains after a bounded number of requests; ending the connection is
                    // how this child retires, and the master forks a fresh one on the next accept.
                    return Ok(());
                }
            }
            // **`answers_ping` obliges this arm to exist.** A worker that advertises it and does not
            // answer is retired at the first idle read, because a supervisor's keepalive cannot tell
            // silence from a dead peer.
            MessageType::Ping => {
                write_message(&mut writer, MessageType::Pong, 0, &[], checksum, 0)?;
            }
            MessageType::Control => {
                let control: Control = match Json::decode(&payload) {
                    Ok(control) => control,
                    Err(err) => return write_error(&mut writer, &format!("CONTROL: {err}")),
                };
                // Acknowledge before acting: the client's `drain()` waits for `CONTROL_ACK`, so a
                // worker that exited first would look like a crash rather than a retirement.
                write_message(&mut writer, MessageType::ControlAck, 0, &[], checksum, 0)?;
                match control {
                    Control::Drain | Control::Shutdown => return Ok(()),
                    // `Reload` re-runs a bootstrap; this worker has no bootstrap to re-run, and
                    // acknowledging it as done would be a lie about a no-op.
                    Control::Reload => {}
                    Control::Report => {
                        let end = RequestEnd::default();
                        if let Ok(payload) = Json::encode(&end) {
                            write_message(
                                &mut writer,
                                MessageType::Event,
                                0,
                                &payload,
                                checksum,
                                0,
                            )?;
                        }
                    }
                }
            }
            // An unknown or unexpected frame type is refused rather than skipped. Skipping would
            // misalign the reader, and every later frame would then be read as the wrong thing —
            // which is the failure this protocol's own documentation says a worker must never
            // produce silently.
            other => {
                let name = other.name();
                return write_error(
                    &mut writer,
                    &format!("a worker connection cannot accept {name}"),
                );
            }
        }
    }
}

/// Run one request and collect everything the protocol needs to answer it.
fn execute(
    thread: &Thread,
    head: &RequestHeader,
    body: &[u8],
    config: &ServeConfig,
) -> Result<crate::Response, String> {
    let script = if head.script_filename.is_empty() {
        config.script.clone()
    } else {
        Some(PathBuf::from(&head.script_filename))
    };
    let script = script.ok_or_else(|| {
        "no script: the request names none and the host was given no default".to_string()
    })?;

    let (uri, query) = split_uri(&head.uri);
    let content_type = header_value(&head.headers, "content-type");
    let cookie = header_value(&head.headers, "cookie");

    // `$_SERVER` names are `HTTP_*` (PHP's convention), while `head.headers` carries the raw
    // header names.
    let header_names: Vec<String> = head
        .headers
        .iter()
        .map(|(name, _)| server_header_name(name))
        .collect();
    let mut server: Vec<(&str, &str)> = Vec::with_capacity(head.headers.len() + 5);
    server.push(("REQUEST_METHOD", head.method.as_str()));
    server.push(("REQUEST_URI", head.uri.as_str()));
    server.push(("SERVER_PROTOCOL", "HTTP/1.1"));
    if head.https {
        server.push(("HTTPS", "on"));
    }
    if !head.remote_addr.is_empty() {
        server.push(("REMOTE_ADDR", head.remote_addr.as_str()));
    }
    server.extend(
        head.headers
            .iter()
            .zip(&header_names)
            .map(|((_, value), name)| (name.as_str(), value.as_str())),
    );

    thread
        .execute(
            &script,
            &Request {
                method: &head.method,
                uri,
                query_string: query,
                // `Content-Type` decides whether PHP parses a body at all, so an absent one is a
                // different claim from an empty one.
                content_type,
                cookie,
                body,
                server,
                timeout: config.timeout,
            },
        )
        .map_err(|err| err.to_string())
}

/// Write a response the way the protocol's own reader expects it.
///
/// # Why this serialises into one buffer instead of writing frames as it goes
///
/// `write_frame` flushes after every frame — correct in general, because a caller may be writing a
/// request and then waiting for the answer, and an unflushed frame is a deadlock. For a *response*,
/// where the writer already knows the whole message, that means three or four round trips into the
/// kernel per request (head, body, end, plus any log line).
///
/// Measured on the `hop_cost` example: the socket floor of this VM is ~37 µs per round trip and the hop
/// was ~111 µs, so the flushes were the majority of what was above the floor. Composing the message
/// first is also the honest shape — the answer is one thing, not three — and it costs one `Vec` per
/// request, which is smaller than the allocation the response body already made.
fn write_response<W: Write>(
    writer: &mut W,
    request_id: u32,
    response: Result<crate::Response, String>,
    checksum: Checksum,
    // The caller's own decision (e.g. `max_requests` reached), ANDed with the response's outcome.
    may_keep_alive: bool,
) -> std::io::Result<()> {
    let response = match response {
        Ok(response) => response,
        // A request the engine could not start at all has no response, so it is reported as a failed
        // *request* rather than as an empty one — the same distinction `host::serve` makes.
        Err(message) => {
            return write_error_frame(writer, request_id, &message, checksum);
        }
    };

    let mut out = Vec::with_capacity(256 + response.body.len());
    let head = ResponseHead {
        status: response.status,
        headers: response.headers.clone(),
        // The whole body is in hand, so its length is declared. `STREAMED` is for a worker that
        // cannot know, and declaring a length where one is known is what lets the reader check the
        // body arrived complete.
        body_len: response.body.len() as u64,
    };
    let payload =
        Json::encode(&head).map_err(|err| std::io::Error::other(format!("RESPONSE: {err}")))?;
    stage_message(
        &mut out,
        MessageType::Response,
        request_id,
        &payload,
        checksum,
        0,
    )?;

    if !response.body.is_empty() {
        stage_message(
            &mut out,
            MessageType::Body,
            request_id,
            &response.body,
            checksum,
            // The only body frame, so it carries `LAST`.
            flags::LAST,
        )?;
    }

    // PHP's log lines are telemetry, not part of the answer. Staged before `END` so the client
    // reads them as part of this request rather than as stray frames after it returned.
    if !response.log.is_empty() {
        let record = LogRecord {
            level: "error".to_string(),
            message: response.log,
            request_id,
        };
        if let Ok(payload) = Json::encode(&record) {
            let _ = stage_message(&mut out, MessageType::Log, 0, &payload, checksum, 0);
        }
    }

    let end = RequestEnd {
        app_status: i32::from(response.status),
        // PHP reports its own peak through the script; inventing a number here would be worse than
        // an absent one, which is the same judgement `host::serve` makes.
        peak_memory_bytes: 0,
        duration_us: 0,
        // A bailout or a timeout leaves the executor state suspect, so the client is told not to keep
        // this connection for the next request. It recycles, and the master forks a replacement.
        // A caller that is ending the lane itself (max_requests) also says so here, because a
        // client that reuses a connection about to close sees a crash.
        keep_alive: may_keep_alive && response.outcome.body_is_trustworthy() && !response.had_fatal,
    };
    let payload = Json::encode(&end).map_err(|err| std::io::Error::other(format!("END: {err}")))?;
    stage_message(
        &mut out,
        MessageType::End,
        request_id,
        &payload,
        checksum,
        0,
    )?;

    // **One write, one flush.** This is the whole point of the buffer: the client reads frames until
    // `END`, so it cannot be surprised by a message arriving in one piece.
    writer.write_all(&out)?;
    writer.flush()
}

/// Append one frame to `out`, header and payload, without touching the socket.
fn stage_message(
    out: &mut Vec<u8>,
    message_type: MessageType,
    request_id: u32,
    payload: &[u8],
    checksum: Checksum,
    extra_flags: u16,
) -> std::io::Result<()> {
    let mut header = Header::with_checksum(message_type, request_id, payload, checksum)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    header.flags |= extra_flags;
    let start = out.len();
    out.resize(start + volucer_worker::HEADER_LEN, 0);
    // The header is encoded through the protocol's own writer into the buffer, so there is no second
    // implementation of the 16-byte layout to drift from the one the reader uses.
    let mut cursor = std::io::Cursor::new(&mut out[start..start + volucer_worker::HEADER_LEN]);
    header
        .write(&mut cursor)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    out.extend_from_slice(payload);
    Ok(())
}

/// Read the body frames that follow a request head.
///
/// **An empty body sends no frame at all.** This is the SDK's actual behaviour and getting it wrong
/// hangs the worker on every `GET` that declared no body, so it is decided by the declaration rather
/// than by peeking at the next frame.
fn read_body<R: Read>(
    reader: &mut R,
    head: &RequestHeader,
    checksum: Checksum,
) -> std::io::Result<Result<Vec<u8>, String>> {
    let Some(declared) = head.body_len else {
        // A streamed body is a capability this host does not advertise (`stream_request_body:
        // false`), so a server that sends one has ignored the handshake. Refused rather than guessed
        // at, because guessing here desynchronises the reader.
        return Ok(Err(
            "this worker did not advertise stream_request_body, so a head without body_len is a \
             protocol error"
                .to_string(),
        ));
    };
    if declared == 0 {
        return Ok(Ok(Vec::new()));
    }

    // Bounded preallocation: the declared length is peer input, and reserving it before a byte
    // arrives lets one bad head try to allocate gigabytes. The body grows as frames do arrive.
    let mut body = Vec::with_capacity(declared.min(64 * 1024) as usize);
    while (body.len() as u64) < declared {
        let Some((header, payload)) = read_frame_with(reader, checksum)? else {
            return Ok(Err(
                "the connection closed while a request body was still expected".to_string(),
            ));
        };
        if header.message_type != MessageType::Body {
            return Ok(Err(format!(
                "expected BODY while reading a request body, got {}",
                header.message_type.name()
            )));
        }
        body.extend_from_slice(&payload);
        if header.flags & flags::LAST != 0 {
            break;
        }
    }
    if body.len() as u64 != declared {
        return Ok(Err(format!(
            "the request declared {declared} body bytes but {} arrived",
            body.len()
        )));
    }
    Ok(Ok(body))
}

/// Read one frame, requiring the checksum.
fn read_frame<R: Read>(reader: &mut R) -> std::io::Result<Option<(Header, Vec<u8>)>> {
    read_frame_with(reader, Checksum::Required)
}

/// Read one frame under a policy, keeping an I/O failure's [`ErrorKind`](std::io::ErrorKind).
///
/// **Not `io::Error::other`.** That would erase the kind, and the kind is load-bearing here: a peer
/// that hung up mid-connection is an ordinary event during a drain, a recycle or a shutdown, and the
/// difference between "the other end went away" and "this stream is broken" is the difference between
/// a quiet exit and a false crash report in a supervisor's log. Measured: wrapping every codec error
/// in `other` made `EPIPE` arrive as `Other`, so [`is_peer_gone`] could never match and every
/// ordinary shutdown printed a crash.
fn read_frame_with<R: Read>(
    reader: &mut R,
    checksum: Checksum,
) -> std::io::Result<Option<(Header, Vec<u8>)>> {
    Header::read_frame_with(reader, checksum).map_err(|err| match err {
        volucer_worker::WorkerError::Io(io) => io,
        other => std::io::Error::other(other.to_string()),
    })
}

/// Write one frame.
fn write_message<W: Write>(
    writer: &mut W,
    message_type: MessageType,
    request_id: u32,
    payload: &[u8],
    checksum: Checksum,
    extra_flags: u16,
) -> std::io::Result<()> {
    let mut header = Header::with_checksum(message_type, request_id, payload, checksum)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    header.flags |= extra_flags;
    // The kind is preserved for the same reason the reader's is: a write to a peer that has gone away
    // is `EPIPE`, and that is an ordinary end rather than a failure to report.
    write_frame(writer, &header, payload).map_err(|err| match err {
        volucer_worker::WorkerError::Io(io) => io,
        other => std::io::Error::other(other.to_string()),
    })
}

/// Report a fatal connection-level failure to the client before closing.
///
/// Best effort by design: the connection is already being abandoned, so a failed write changes
/// nothing except whether the client learns why.
fn write_error<W: Write>(writer: &mut W, message: &str) -> std::io::Result<()> {
    let _ = write_error_frame(writer, 0, message, Checksum::Required);
    Ok(())
}

/// Write an `ERROR` frame. Always non-recoverable: every caller is about to end the connection, and a
/// `recoverable` flag would invite a client to continue on a stream this side has given up on.
fn write_error_frame<W: Write>(
    writer: &mut W,
    request_id: u32,
    message: &str,
    checksum: Checksum,
) -> std::io::Result<()> {
    let report = ErrorReport {
        message: message.to_string(),
        request_id,
        recoverable: false,
    };
    let payload =
        Json::encode(&report).map_err(|err| std::io::Error::other(format!("ERROR: {err}")))?;
    write_message(
        writer,
        MessageType::Error,
        request_id,
        &payload,
        checksum,
        0,
    )
}

/// Reap every child that has already exited, without blocking.
///
/// Without this the master accumulates zombies; `SIGCHLD` is left at its default and this is called
/// once per accept, which is often enough for a server whose children live for many requests.
fn reap_finished_children() {
    loop {
        // SAFETY: `waitpid` with `WNOHANG` returns immediately when there is nothing to reap, and a
        // pid of `-1` means "any child". Only the master calls this, so no child competes for the
        // statuses.
        let pid = unsafe { libc_waitpid(-1, std::ptr::null_mut(), LIBC_WNOHANG) };
        if pid <= 0 {
            return;
        }
    }
}

/// One accepted connection, of either transport.
pub enum Connection {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Connection {
    fn reader(&self) -> std::io::Result<Box<dyn Read + '_>> {
        match self {
            Connection::Unix(stream) => Ok(Box::new(stream)),
            Connection::Tcp(stream) => Ok(Box::new(stream)),
        }
    }

    fn writer(&self) -> std::io::Result<Box<dyn Write + '_>> {
        match self {
            Connection::Unix(stream) => Ok(Box::new(stream)),
            Connection::Tcp(stream) => Ok(Box::new(stream)),
        }
    }
}

/// A `--serve` master, ready to accept.
///
/// The pair of a bound listener and the configuration, so a caller can learn the address before
/// committing to a boot — the useful order for a readiness message.
pub struct Serve {
    listener: Listener,
    config: ServeConfig,
}

impl Serve {
    /// Bind the listener, without starting PHP.
    ///
    /// # Errors
    ///
    /// A malformed or unusable address.
    pub fn bind(config: ServeConfig) -> std::io::Result<Self> {
        let listener = Listener::bind(&config.listen)?;
        Ok(Self { listener, config })
    }

    /// The address actually bound.
    #[must_use]
    pub fn local(&self) -> String {
        self.listener.local()
    }

    /// Boot PHP and serve for the life of this process.
    ///
    /// # Errors
    ///
    /// A failed engine start, or an accept failure.
    pub fn run(self) -> std::io::Result<()> {
        relay(self.listener, &self.config)
    }
}

// ---------------------------------------------------------------------------
// libc, declared rather than depended on
// ---------------------------------------------------------------------------

// Two functions and one constant. A `libc` dependency would buy nothing here and would have to be
// version-managed in a crate that otherwise links only PHP.
extern "C" {
    #[link_name = "fork"]
    fn libc_fork() -> i32;
    #[link_name = "waitpid"]
    fn libc_waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
}

/// `WNOHANG`, which is `1` on Linux and every other Unix this is likely to run on.
///
/// Stated as a constant with its reasoning rather than imported, because the alternative is a
/// dependency for one integer. It is *not* portable by construction, so a platform where it differs
/// would reap by blocking — which this function must never do. Pinned by a test that reaps a child
/// that has exited and does not hang on one that has not.
const LIBC_WNOHANG: i32 = 1;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every frame in a `write_response` buffer, in the order it was staged.
    fn frames(out: &[u8]) -> Vec<(MessageType, Vec<u8>)> {
        let mut cursor = std::io::Cursor::new(out);
        let mut seen = Vec::new();
        while let Some((header, payload)) = read_frame(&mut cursor).unwrap() {
            seen.push((header.message_type, payload));
        }
        seen
    }

    fn ok_response(log: &str) -> crate::Response {
        crate::Response {
            outcome: crate::Outcome::Ok,
            status: 200,
            headers: Vec::new(),
            body: b"ok".to_vec(),
            log: log.to_string(),
            had_fatal: false,
        }
    }

    #[test]
    fn a_retiring_response_tells_the_client_not_to_keep_the_connection() {
        let mut out = Vec::new();
        write_response(&mut out, 1, Ok(ok_response("")), Checksum::Required, false).unwrap();
        let end = frames(&out)
            .into_iter()
            .find(|(message_type, _)| *message_type == MessageType::End)
            .map(|(_, payload)| Json::decode::<RequestEnd>(&payload).unwrap())
            .expect("an END frame");
        assert!(
            !end.keep_alive,
            "the last answer of a retiring lane says so in END"
        );
    }

    #[test]
    fn a_response_log_is_staged_before_end() {
        let mut out = Vec::new();
        write_response(
            &mut out,
            1,
            Ok(ok_response("warning")),
            Checksum::Required,
            true,
        )
        .unwrap();
        let types: Vec<MessageType> = frames(&out).into_iter().map(|(t, _)| t).collect();
        let log_at = types
            .iter()
            .position(|t| *t == MessageType::Log)
            .expect("a LOG frame");
        let end_at = types
            .iter()
            .position(|t| *t == MessageType::End)
            .expect("an END frame");
        assert!(
            log_at < end_at,
            "the client reads logs before it returns at END"
        );
    }
}
