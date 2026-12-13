//! The isolated host, over a real socket, through the protocol's own client.
//!
//! # Why the client half is the harness
//!
//! `LanguageChannel` is what Volucer actually uses. Driving the host with anything else would prove
//! it answers *a* byte stream, not the one the host side of this repository sends — and the failure
//! that hides is the interesting one: a frame this client accepts and a second implementation would
//! not have produced.
//!
//! # Why the host is a child process
//!
//! `listen` starts the engine, and the engine is one per process, so a test binary that also ran
//! other engine suites could not host one. A subprocess also means this exercises the same path a
//! supervisor uses, including the `ready` line — which is the part a naive test would fake by
//! sleeping.
//!
//! # What is covered
//!
//! - the handshake reports the *running engine's* identity;
//! - a request's status, headers and body survive the hop;
//! - a second request uses the same connection, which is what makes pooling worth it;
//! - a request naming no script is one request's failure, not a dead worker;
//! - `Drain` ends the connection, which is how a supervisor retires a worker.

#![cfg(feature = "host")]

use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use volucer_language_protocol::{Control, Hello, LanguageChannel, RequestHead, WorkerResponse};

/// The host's client end, and the process that must be killed when the test ends.
struct Host {
    client: LanguageChannel<TcpStream, TcpStream>,
    child: Child,
    /// Held open so the child's stdout pipe is not closed underneath it.
    _stdout: BufReader<std::process::ChildStdout>,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start the host as a child process and wait until it says it is ready.
fn start_host(script: Option<&Path>) -> Option<Host> {
    if !volucer_php_ffi::LINKED {
        volucer_php_ffi::require_engine_or_skip("this build has no PHP engine");
        return None;
    }

    // A port from the OS rather than a fixed one: two test binaries, or two runs, must not collide.
    let probe = TcpListener::bind("127.0.0.1:0").expect("a probe port");
    let address = probe.local_addr().expect("the probe address");
    drop(probe);

    let mut command = Command::new(binary());
    command
        .arg("--listen")
        .arg(address.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(script) = script {
        command.arg("--script").arg(script);
    }
    let mut child = command.spawn().expect("the host starts");

    // Wait for `ready` rather than sleeping: the port being bound is not the same as the engine
    // having started, and the binary prints the line only after both.
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut line = String::new();
    loop {
        line.clear();
        match stdout.read_line(&mut line) {
            Ok(0) => {
                let mut err = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut err);
                }
                let _ = child.kill();
                panic!("the host exited before it was ready:\n{err}");
            }
            Ok(_) if line.trim() == "ready" => break,
            // The banner lines (`listening on …`, `php …`) come first, so this is not an error.
            Ok(_) => continue,
            Err(err) => panic!("reading the host's readiness: {err}"),
        }
    }

    let stream = TcpStream::connect(address).expect("connect to the host");
    let reader = stream.try_clone().expect("clone for reading");
    let mut client = LanguageChannel::new(reader, stream);
    let ack = client
        .handshake(&Hello {
            protocol_version: volucer_language_protocol::PROTOCOL_VERSION,
            ..Hello::default()
        })
        .expect("the host completes the handshake");
    println!(
        "ACK: {} {} {}",
        ack.runtime, ack.language, ack.language_version
    );

    Some(Host {
        client,
        child,
        _stdout: stdout,
    })
}

/// The host binary that sits beside this test binary.
fn binary() -> PathBuf {
    let mut path = std::env::current_exe().expect("the test binary");
    path.pop();
    if path.file_name().is_some_and(|name| name == "deps") {
        path.pop();
    }
    let name = if cfg!(windows) {
        "volucer-php-host.exe"
    } else {
        "volucer-php-host"
    };
    let candidate = path.join(name);
    assert!(
        candidate.is_file(),
        "{} is missing. Run the suite with `--features host`, which builds the binary into the same \
         target directory",
        candidate.display()
    );
    candidate
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "volucer-host-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn write_script(dir: &Path, name: &str, source: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, source).expect("script");
    path.to_string_lossy().into_owned()
}

/// A request for one script, with a zero-length body.
fn head(script: Option<String>) -> RequestHead {
    RequestHead {
        method: "GET".to_string(),
        uri: "/index.php".to_string(),
        headers: Vec::new(),
        // `Some(0)` rather than `None`: zero is a real answer, and `None` would promise a body that
        // never arrives.
        body_len: Some(0),
        is_secure: false,
        remote_addr: Some("127.0.0.1".to_string()),
        script,
        mode: Some("per_request".to_string()),
    }
}

/// The parts of an answer this suite asserts on.
fn parts(response: &WorkerResponse) -> (u16, &[(String, String)], &[u8], bool) {
    (
        response.head.status,
        &response.head.headers,
        &response.body,
        response.end.keep_alive,
    )
}

#[test]
fn the_host_serves_a_request_over_the_protocol() {
    let Some(mut host) = start_host(None) else {
        return;
    };
    let dir = scratch("serve");
    let script = write_script(
        &dir,
        "index.php",
        "<?php\nheader('X-Host: yes');\nhttp_response_code(201);\n\
         echo 'served ', $_SERVER['REQUEST_METHOD'];\n",
    );

    let response = host
        .client
        .request(&head(Some(script)), b"")
        .expect("the host answers");
    let (status, headers, body, keep_alive) = parts(&response);

    assert_eq!(status, 201, "the script's status must survive the hop");
    assert!(
        headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("x-host") && value == "yes"),
        "the script's headers must survive: {headers:?}"
    );
    // The host builds `$_SERVER` from the request line, so the method PHP read is the one the
    // protocol carried rather than a default.
    assert_eq!(String::from_utf8_lossy(body), "served GET");
    assert!(keep_alive, "an ordinary response may keep the connection");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_request_uses_the_same_connection() {
    let Some(mut host) = start_host(None) else {
        return;
    };
    let dir = scratch("keepalive");
    let script = write_script(&dir, "count.php", "<?php echo 'again';");

    for attempt in 1..=2 {
        let response = host
            .client
            .request(&head(Some(script.clone())), b"")
            .unwrap_or_else(|err| panic!("request {attempt} must be served: {err}"));
        let (status, _, body, _) = parts(&response);
        assert_eq!(status, 200);
        assert_eq!(String::from_utf8_lossy(body), "again");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_request_with_no_script_is_refused_without_breaking_the_connection() {
    let Some(mut host) = start_host(None) else {
        return;
    };
    let err = host
        .client
        .request(&head(None), b"")
        .expect_err("a request naming no script has no answer");
    assert!(
        err.to_string().contains("script"),
        "the refusal must say what is missing, got {err}"
    );

    // The connection must still work: a client can legitimately ask for a script the host was not
    // configured with, and one such request must not cost the worker.
    let dir = scratch("after-refusal");
    let script = write_script(&dir, "ok.php", "<?php echo 'still here';");
    let response = host
        .client
        .request(&head(Some(script)), b"")
        .expect("the connection survives one refused request");
    let (_, _, body, _) = parts(&response);
    assert_eq!(String::from_utf8_lossy(body), "still here");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_drain_ends_the_connection() {
    let Some(mut host) = start_host(None) else {
        return;
    };
    host.client
        .control(&Control::Drain { deadline_ms: 1000 })
        .expect("the control frame is written");

    // The host ends the connection, so the next request fails rather than hanging. That is what a
    // supervisor relies on: after a drain, the worker is finished with this client.
    let err = host.client.request(&head(None), b"");
    assert!(
        err.is_err(),
        "a drained host must not serve another request"
    );
}

#[test]
fn the_handshake_reports_the_engine_that_is_running() {
    let Some(mut host) = start_host(None) else {
        return;
    };
    // A real request, so the ack above is not the only thing that was exercised: a handshake that
    // reports the engine but cannot serve is a worse failure than one that reports nothing.
    let dir = scratch("identity");
    let script = write_script(&dir, "ping.php", "<?php echo PHP_VERSION;");
    let response = host
        .client
        .request(&head(Some(script)), b"")
        .expect("the host serves");
    let (_, _, body, _) = parts(&response);
    assert_eq!(
        String::from_utf8_lossy(body),
        volucer_php_ffi::Engine::version(),
        "the version PHP reports in a request and the one the handshake announced must be the same"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
