//! What the relay hop costs: the measurement that decides whether Volucer should `fork()` itself.
//!
//! # The question
//!
//! Two designs give a child a PHP engine:
//!
//! 1. **`--serve`, as built.** A separate host process owns the relay, a child is forked from it, and
//!    every request crosses a unix socket and is re-framed into a `REQUEST`.
//! 2. **Volucer forks itself.** Volucer already holds the accepted client socket, so a forked child
//!    would inherit it and answer directly: no relay, no supervisor, no second process. The cost is
//!    that the fork happens in a mature multithreaded process.
//!
//! Design 2 is only worth its risk if design 1's hop is *expensive*. That has never been measured, and
//! the 13–26% in the backend docs is embedded mode's whole in-process advantage (interpreter + request
//! lifecycle), not a hop. So this measures the hop alone.
//!
//! # The method
//!
//! One process, one engine, one attached thread, one prepared request. Then the same request is:
//!
//! - **in-process** — `Thread::execute`, what a module does;
//! - **over a relay** — framed and written to a unix socket to a forked child running
//!   `serve::serve_connection`, which executes and frames the answer back.
//!
//! Everything else is identical, so the difference is the transport: two socket round trips, two
//! frame encodes, two frame parses, one CRC per frame, and the extra process hops.
//!
//! Run it with:
//!
//! ```text
//! PHP_SDK_PATH=<nts sdk> cargo run --release -p volucer-php-ffi --features host,serve \
//!     --example hop_cost -- /path/to/tiny.php 20000
//! ```

#![cfg(all(unix, feature = "serve"))]

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Instant;

use volucer_php_ffi::serve::{serve_connection, Connection, ServeConfig};
use volucer_php_ffi::{Engine, Request};
use volucer_worker::{
    write_frame, Checksum, Codec, Header, Hello, Json, MessageType, RequestHeader, PROTOCOL_VERSION,
};

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let script = args
        .next()
        .map(PathBuf::from)
        .ok_or("usage: hop_cost <script.php> [iterations]")?;
    let iterations: usize = args
        .next()
        .map(|raw| raw.parse().map_err(|_| "iterations must be a number"))
        .transpose()?
        .unwrap_or(20_000);

    if !volucer_php_ffi::LINKED {
        return Err("built without PHP_SDK_PATH, so there is no engine to measure".to_string());
    }

    let engine = Engine::start().map_err(|err| err.to_string())?;
    volucer_php_ffi::fork_requires_nts(Engine::is_thread_safe()).map_err(|err| err.to_string())?;
    let handle = engine.handle();

    // A pair of connected unix sockets: one end is the "client", the other is handed to the forked
    // child as the accepted connection. A `socketpair` is the cheapest possible relay — no path, no
    // bind, no accept — so any cost measured here is the framing and the process hop, not filesystem
    // work that a real relay has and this deliberately does not.
    let (ours, theirs) = UnixStream::pair().map_err(|err| err.to_string())?;

    let boot = 1;
    let config = ServeConfig::default();
    // SAFETY: the child touches only its own copy of `theirs`, `config` and `handle`, none of which
    // the parent mutates afterwards. The fork is taken here, on the thread that booted the engine, so
    // the child's inherited owner identity still matches (see `adopt_after_fork`).
    let pid = unsafe { libc_fork() };
    if pid < 0 {
        return Err(format!("fork: {}", std::io::Error::last_os_error()));
    }
    if pid == 0 {
        // The child: adopt the inherited engine, attach this thread, serve the pair until it closes.
        drop(ours);
        let code = match volucer_php_ffi::adopt_after_fork().and_then(|()| handle.attach()) {
            Ok(thread) => {
                let _ = serve_connection(Connection::Unix(theirs), &thread, &config, boot);
                0
            }
            Err(err) => {
                eprintln!("child: {err}");
                1
            }
        };
        std::process::exit(code);
    }
    drop(theirs);

    // The parent: the engine's one thread is this one, as in `--serve`'s master.
    let thread = handle.attach().map_err(|err| err.to_string())?;
    let mut client = Client {
        stream: ours,
        checksum: Checksum::Required,
    };
    client.handshake()?;

    let script_text = script.display().to_string();
    let path_translated = script.canonicalize().map_err(|err| err.to_string())?;

    // **Warm first, and warm the same way for both.** OPcache, the script's compiled form, PHP's
    // allocator and the kernel's socket buffers otherwise land in whichever loop runs first, and that
    // artefact is bigger than the effect being measured.
    for _ in 0..200 {
        run_in_process(&thread, &path_translated)?;
        client.request(&script_text)?;
    }

    let in_process = time(iterations, |_| {
        run_in_process(&thread, &path_translated).map(|_| ())
    })?;
    let over_relay = time(iterations, |_| client.request(&script_text).map(|_| ()))?;

    let delta_us = over_relay - in_process;
    println!("script      {}", script.display());
    println!("iterations  {iterations}");
    println!("in-process  {in_process:8.2} µs/request   (Thread::execute)");
    println!("over relay  {over_relay:8.2} µs/request   (UnixStream + worker protocol)");
    println!(
        "hop         {delta_us:8.2} µs/request   ({:+.1}%)",
        (over_relay / in_process - 1.0) * 100.0
    );
    // What it means in the only units that decide a design: how many requests per core the hop costs.
    let rps = |us: f64| 1_000_000.0 / us;
    println!(
        "throughput  {:8.0} vs {:8.0} rps per lane",
        rps(in_process),
        rps(over_relay)
    );

    // **The floor, and the reason this harness prints it.** A round trip on a unix socket pair, with no
    // PHP and no protocol in it at all, is the least this transport can cost. Measuring it separates
    // "the hop is expensive" from "this particular framing of the hop is expensive", and those two lead
    // to opposite decisions: the first says fork Volucer itself, the second says change the framing.
    let floor = socket_floor(iterations)?;
    println!("socket floor {floor:7.2} µs/round trip (32 bytes, no PHP, no frames)");
    let framing = over_relay - in_process - floor;
    println!("framing+exec {framing:7.2} µs of the hop is above the socket floor");

    drop(thread);
    engine.stop();
    Ok(())
}

/// The cost of one ping-pong on a unix socket pair, with nothing else in the loop.
///
/// This is the transport's own floor: two `write`s, two `read`s, and two trips through the scheduler.
/// Anything the relay costs beyond this is something the protocol or the process arrangement adds, and
/// that is a thing a design can change rather than a property of the kernel.
fn socket_floor(iterations: usize) -> Result<f64, String> {
    let (mut a, mut b) = UnixStream::pair().map_err(|err| err.to_string())?;
    let mut buf = [0u8; 32];
    let worker = std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        for _ in 0..iterations + 200 {
            if b.read_exact(&mut buf).is_err() {
                return;
            }
            if b.write_all(&buf).is_err() {
                return;
            }
        }
    });
    use std::io::{Read as _, Write as _};
    for _ in 0..200 {
        a.write_all(&buf).map_err(|err| err.to_string())?;
        a.read_exact(&mut buf).map_err(|err| err.to_string())?;
    }
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        a.write_all(&buf).map_err(|err| err.to_string())?;
        a.read_exact(&mut buf).map_err(|err| err.to_string())?;
        samples.push(start.elapsed().as_nanos() as f64 / 1000.0);
    }
    drop(a);
    let _ = worker.join();
    samples.sort_by(|x, y| x.partial_cmp(y).expect("no NaN"));
    Ok(samples[samples.len() / 2])
}

fn time(
    iterations: usize,
    mut body: impl FnMut(usize) -> Result<(), String>,
) -> Result<f64, String> {
    // Per-call timing avoids a running total in the hot loop, which for a measurement this small
    // would itself be a visible fraction of the number.
    let mut samples = Vec::with_capacity(iterations);
    for index in 0..iterations {
        let start = Instant::now();
        body(index)?;
        samples.push(start.elapsed().as_nanos() as f64 / 1000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN in a duration"));
    // **The median, not the mean.** A request that waits for the scheduler or for a socket buffer
    // adds to a mean and says nothing about the transport; the median describes the ordinary case,
    // which is what a design decision should be made on.
    Ok(samples[samples.len() / 2])
}

fn run_in_process(thread: &volucer_php_ffi::Thread, path: &std::path::Path) -> Result<(), String> {
    thread
        .execute(
            path,
            &Request {
                method: "GET",
                uri: "/",
                query_string: "",
                content_type: None,
                cookie: None,
                body: b"",
                server: vec![("REQUEST_METHOD", "GET"), ("REQUEST_URI", "/")],
                timeout: None,
            },
        )
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// The smallest client that can drive one connection: handshake, then one request at a time.
struct Client {
    stream: UnixStream,
    checksum: Checksum,
}

impl Client {
    fn handshake(&mut self) -> Result<(), String> {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
        };
        self.send(MessageType::Hello, 0, &encode(&hello)?, 0)?;
        let (header, _) = self.read()?;
        if header.message_type != MessageType::HelloAck {
            return Err(format!(
                "expected HELLO_ACK, got {}",
                header.message_type.name()
            ));
        }
        Ok(())
    }

    fn request(&mut self, script: &str) -> Result<(), String> {
        let head = RequestHeader {
            method: "GET".to_string(),
            uri: "/".to_string(),
            protocol: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            remote_addr: "127.0.0.1".to_string(),
            remote_user: None,
            client_cert: None,
            body_len: Some(0),
            script_filename: script.to_string(),
            https: false,
            websocket: None,
        };
        self.send(MessageType::Request, 1, &encode(&head)?, 0)?;
        // Read to the `END`, which is what the client does. Stopping at the head would measure a
        // shorter exchange and flatter the hop.
        loop {
            let (header, _) = self.read()?;
            if header.message_type == MessageType::End {
                return Ok(());
            }
        }
    }

    fn send(
        &mut self,
        message_type: MessageType,
        request_id: u32,
        payload: &[u8],
        extra: u16,
    ) -> Result<(), String> {
        let mut header = Header::with_checksum(message_type, request_id, payload, self.checksum)
            .map_err(|err| err.to_string())?;
        header.flags |= extra;
        write_frame(&mut self.stream, &header, payload).map_err(|err| err.to_string())
    }

    fn read(&mut self) -> Result<(Header, Vec<u8>), String> {
        Header::read_frame_with(&mut self.stream, self.checksum)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "the child closed the connection".to_string())
    }
}

/// Encode any protocol message as JSON.
///
/// `serde` itself is not a dependency of this crate, so the bound is expressed through the codec's own
/// trait rather than by naming a crate the example cannot see.
fn encode<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, String> {
    Json::encode(value).map_err(|err| err.to_string())
}

extern "C" {
    #[link_name = "fork"]
    fn libc_fork() -> i32;
}
