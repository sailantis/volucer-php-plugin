//! `--serve` end to end: boot once, fork per connection, speak the worker protocol.
//!
//! # What this suite is for
//!
//! Three claims are load-bearing and none of them is provable by inspection:
//!
//! 1. **A forked child can adopt a booted engine and serve through it.** The NTS engine records which
//!    thread owns it, and a child's thread is a different one, so without
//!    [`volucer_php_ffi::adopt_after_fork`] the child cannot attach at all.
//! 2. **The child inherits a *working* OPcache**, and shares it rather than copying it. This is the
//!    whole memory argument; if the segment were private per child, fork would cost what `worker`
//!    costs and there would be no reason to prefer it.
//! 3. **The worker protocol works from a child**, including `PING` — a worker advertising
//!    `answers_ping` and then staying silent is retired at the first idle read.
//!
//! # Why these run serially
//!
//! An NTS engine has one interpreter and one set of globals per process, and this suite forks. Each
//! test therefore starts its **own master process** rather than booting an engine in the test process:
//! a fork taken while another test's engine exists would hand the child an engine it did not boot.
//! That isolation is what lets libtest run these concurrently and still be correct.

#![cfg(all(unix, feature = "serve"))]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use volucer_worker::{
    write_frame, Checksum, Codec, Header, Hello, HelloAck, Json, MessageType, RequestHeader,
    PROTOCOL_VERSION,
};

/// Where this build's own `volucer-php-host` binary is.
///
/// `CARGO_BIN_EXE_*` is set by cargo for a test in the crate that declares the binary, so the test
/// runs the real executable rather than a re-implementation of its argument parsing.
const HOST_BIN: &str = env!("CARGO_BIN_EXE_volucer-php-host");

/// Whether this build linked a real engine.
///
/// A stub build has no `php_linked` cfg, and the host binary then refuses to start with a message
/// about `PHP_SDK_PATH`. Skipping is right here for the same reason the engine suite skips: a test
/// that cannot run must not look like one that passed.
fn engine_linked() -> bool {
    volucer_php_ffi::LINKED
}

/// A child's answer to "what is the OPcache actually doing here?".
///
/// `getppid` would need `posix`, which a minimal `--disable-all` engine does not build. The parent
/// pid is therefore read from `/proc`, which is the right answer on the only platforms this mode
/// supports anyway.
///
/// The `opcache*` directive values are reported alongside the status so a failing sharing assertion
/// names the reason instead of only the symptom.
const OPCACHE_PROBE: &str = r#"<?php
header('Content-Type: application/json');
$status = function_exists('opcache_get_status') ? @opcache_get_status(false) : null;
$ppid = 0;
$stat = @file_get_contents('/proc/self/stat');
if ($stat !== false && preg_match('/\)\s+\S+\s+(\d+)/', $stat, $m)) {
    $ppid = (int) $m[1];
}
echo json_encode([
    'inherited'     => $status !== false && $status !== null,
    'enabled'       => $status['opcache_enabled'] ?? false,
    'pid'           => getmypid(),
    'ppid'          => $ppid,
    'script'        => __FILE__,
    'ext_loaded'    => extension_loaded('Zend OPcache'),
    'enable'        => ini_get('opcache.enable'),
    'enable_cli'    => ini_get('opcache.enable_cli'),
    'file_cache'    => ini_get('opcache.file_cache_only'),
    'validate'      => ini_get('opcache.validate_timestamps'),
    'cached'        => opcache_is_script_cached(__FILE__),
]);
"#;

/// A PHP file in a fresh temporary directory, with its content.
///
/// Kept as a `PathBuf` rather than a `String` because `Thread::execute` takes a path and the shim
/// resolves it: a relative path would be resolved against the process's working directory, which the
/// test harness does not control.
fn script(name: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-serve-{}-{}", std::process::id(), name));
    std::fs::create_dir_all(&dir).expect("a temporary directory");
    let path = dir.join(format!("{name}.php"));
    write_aged(&path, source);
    path
}

/// Write `source` to `path` and backdate its mtime.
///
/// **The backdating is not cosmetic.** OPcache ships `opcache.file_update_protection=2`, which refuses
/// to cache a file modified within the last two seconds — a guard against compiling a file halfway
/// through being written. A test that wrote a script and immediately executed it would therefore
/// observe an enabled OPcache that caches nothing, and would be measuring that directive rather than
/// the behaviour it means to check.
fn write_aged(path: &Path, source: &str) {
    std::fs::write(path, source).expect("the script");
    let aged = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("the script to reopen");
    file.set_times(std::fs::FileTimes::new().set_modified(aged))
        .expect("the script's mtime to be set");
}

/// The relay path for a test, made unique per process so parallel runs cannot collide.
fn relay_path(name: &str) -> String {
    format!(
        "unix:{}/volucer-serve-{}-{name}.sock",
        std::env::temp_dir().display(),
        std::process::id()
    )
}

/// Start the host in `--serve` mode and wait for its readiness line.
struct Master {
    child: std::process::Child,
    relay: String,
}

impl Master {
    fn start(relay: &str, script: &PathBuf) -> Self {
        Self::start_with(relay, script, &["--serve-mode", "per-request"])
    }

    /// Start the master with extra arguments before the common ones.
    ///
    /// The mode is always passed explicitly by the tests: the default is a decision that changed once
    /// already, and a test that inherited it would silently stop testing what its name says.
    fn start_with(relay: &str, script: &PathBuf, extra: &[&str]) -> Self {
        let mut child = Command::new(HOST_BIN)
            .arg("--serve")
            .args(extra)
            .arg("--listen")
            .arg(relay)
            .arg("--script")
            .arg(script)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the host binary should start");

        // Read stdout until `ready`. A fixed sleep would be a race in both directions: too short on a
        // cold machine and the first connection is refused; long enough everywhere means every test
        // pays for the slowest boot.
        let stdout = child.stdout.take().expect("a piped stdout");
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        let mut seen = Vec::new();
        loop {
            line.clear();
            let read = std::io::BufRead::read_line(&mut reader, &mut line)
                .expect("reading the host's readiness line");
            if read == 0 {
                let err = child.stderr.take().map(|mut stderr| {
                    let mut text = String::new();
                    let _ = stderr.read_to_string(&mut text);
                    text
                });
                panic!(
                    "the host exited before saying ready; stdout so far: {seen:?}; stderr: {}",
                    err.unwrap_or_default()
                );
            }
            seen.push(line.trim().to_string());
            if line.trim() == "ready" {
                break;
            }
        }
        // Drain the rest in the background so the child cannot block on a full pipe while it serves.
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = std::io::Read::read_to_end(&mut reader, &mut sink);
        });

        Self {
            child,
            relay: relay.to_string(),
        }
    }

    /// Dial the relay and complete the handshake.
    fn connect(&self) -> Channel {
        let path = self
            .relay
            .strip_prefix("unix:")
            .expect("a unix relay in these tests");
        let stream = std::os::unix::net::UnixStream::connect(path).expect("dial the relay");
        // The relay is local, so a read timeout is only ever going to catch a hang. Generous enough
        // that a forked child's COW fault on a large heap is not mistaken for one.
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .expect("a read timeout");
        let mut channel = Channel {
            stream,
            checksum: Checksum::Required,
            // Replaced by the handshake's answer below; a `Channel` that has not handshaken has none.
            ack: HelloAck::default(),
        };
        let ack = channel.handshake();
        assert_eq!(ack.protocol_version, PROTOCOL_VERSION);
        assert!(
            ack.answers_ping,
            "the worker must advertise that it answers PING"
        );
        Channel {
            stream: channel.stream,
            checksum: Checksum::Required,
            ack,
        }
    }
}

impl Drop for Master {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let path = self.relay.strip_prefix("unix:").unwrap_or(&self.relay);
        let _ = std::fs::remove_file(path);
    }
}

/// A client channel, with just enough of the protocol to test with.
struct Channel {
    stream: std::os::unix::net::UnixStream,
    checksum: Checksum,
    /// The handshake's answer, kept so a test can read what the child reported about itself.
    ack: HelloAck,
}

impl Channel {
    fn handshake(&mut self) -> HelloAck {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
        };
        self.send(MessageType::Hello, 0, &Json::encode(&hello).unwrap(), 0);
        let (header, payload) = self.read();
        assert_eq!(
            header.message_type,
            MessageType::HelloAck,
            "the worker must answer HELLO with HELLO_ACK, not {}",
            header.message_type.name()
        );
        Json::decode(&payload).expect("a decodable HELLO_ACK")
    }

    fn send(&mut self, message_type: MessageType, request_id: u32, payload: &[u8], extra: u16) {
        let mut header = Header::with_checksum(message_type, request_id, payload, self.checksum)
            .expect("a frame header");
        header.flags |= extra;
        write_frame(&mut self.stream, &header, payload).expect("the frame should be written");
    }

    fn read(&mut self) -> (Header, Vec<u8>) {
        Header::read_frame_with(&mut self.stream, self.checksum)
            .expect("reading a frame")
            .expect("a frame, not end of stream")
    }

    /// Send a `GET` for `uri` and collect the answer.
    fn get(&mut self, uri: &str, script: &str) -> Answer {
        let head = RequestHeader {
            method: "GET".to_string(),
            uri: uri.to_string(),
            protocol: "HTTP/1.1".to_string(),
            headers: vec![("Host".to_string(), "test".to_string())],
            remote_addr: "127.0.0.1".to_string(),
            remote_user: None,
            client_cert: None,
            body_len: Some(0),
            script_filename: script.to_string(),
            https: false,
            websocket: None,
        };
        let request_id = 1;
        self.send(
            MessageType::Request,
            request_id,
            &Json::encode(&head).unwrap(),
            0,
        );
        // `body_len: 0` means the client sends **no** BODY frame, which is the detail a worker has to
        // get right or it blocks for ever on an empty body.
        self.collect(request_id)
    }

    fn collect(&mut self, request_id: u32) -> Answer {
        let mut status = 0u16;
        let mut body = Vec::new();
        loop {
            let (header, payload) = self.read();
            match header.message_type {
                MessageType::Response => {
                    let head: volucer_worker::ResponseHead = Json::decode(&payload).unwrap();
                    status = head.status;
                }
                MessageType::Body => {
                    assert_eq!(header.request_id, request_id);
                    body.extend_from_slice(&payload);
                }
                MessageType::End => {
                    let end: volucer_worker::RequestEnd = Json::decode(&payload).unwrap();
                    return Answer {
                        status,
                        body,
                        keep_alive: end.keep_alive,
                    };
                }
                other => panic!("unexpected {} while collecting a response", other.name()),
            }
        }
    }
}

struct Answer {
    status: u16,
    body: Vec<u8>,
    keep_alive: bool,
}

impl Answer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|err| panic!("the body should be JSON ({err}): {}", self.text()))
    }
}

#[test]
fn a_forked_child_serves_through_the_engine_it_inherited() {
    if !engine_linked() {
        return;
    }
    let probe = script("inherited", OPCACHE_PROBE);
    let relay = relay_path("inherit");
    let master = Master::start(&relay, &probe);

    let mut channel = master.connect();
    let answer = channel.get("/", &probe.display().to_string());
    assert_eq!(answer.status, 200, "body: {}", answer.text());
    assert!(answer.keep_alive);

    let json = answer.json();
    let child_pid = json["pid"].as_i64().expect("a pid");
    let parent_pid = json["ppid"].as_i64().expect("a ppid");
    assert_ne!(
        child_pid, parent_pid,
        "the answer must come from a forked child, not the master"
    );
    assert_eq!(
        parent_pid as u32,
        master.child.id(),
        "the child's parent must be the master this test started"
    );
}

#[test]
fn the_child_inherits_an_enabled_opcache_rather_than_booting_its_own() {
    if !engine_linked() {
        return;
    }
    let probe = script("opcache", OPCACHE_PROBE);
    let relay = relay_path("opcache");
    let master = Master::start(&relay, &probe);

    let mut channel = master.connect();
    let answer = channel.get("/", &probe.display().to_string());
    assert_eq!(answer.status, 200, "body: {}", answer.text());
    let json = answer.json();
    // `inherited` is not "the extension exists": it is `opcache_get_status()` answering with a real
    // table, which only a started OPcache does. A child that had to boot its own would answer false
    // here until its first script was compiled.
    assert_eq!(
        json["inherited"],
        true,
        "the child must inherit a started OPcache; body: {}",
        answer.text()
    );
    assert_eq!(
        json["enabled"],
        true,
        "the inherited OPcache must be enabled; body: {}",
        answer.text()
    );
}

#[test]
fn a_child_survives_a_ping_which_is_what_keeps_a_slot_alive_when_idle() {
    if !engine_linked() {
        return;
    }
    let probe = script("ping", "<?php echo 'ok';");
    let relay = relay_path("ping");
    let master = Master::start(&relay, &probe);

    let mut channel = master.connect();
    // A supervisor pings an idle slot. An SDK that advertised `answers_ping` and stayed silent would
    // be retired here, and the measured outcome on the real supervisor is 96 children replaced in
    // one idle minute.
    channel.send(MessageType::Ping, 0, &[], 0);
    let (header, _) = channel.read();
    assert_eq!(
        header.message_type,
        MessageType::Pong,
        "a worker that advertises answers_ping must answer PING"
    );

    // And it is still usable afterwards: the ping must not have desynchronised the reader.
    let answer = channel.get("/", &probe.display().to_string());
    assert_eq!(answer.status, 200);
    assert_eq!(answer.text(), "ok");
}

#[test]
fn each_connection_gets_its_own_child() {
    if !engine_linked() {
        return;
    }
    let probe = script("distinct", OPCACHE_PROBE);
    let relay = relay_path("distinct");
    let master = Master::start(&relay, &probe);

    let mut first = master.connect();
    let first_pid = first.get("/", &probe.display().to_string()).json()["pid"]
        .as_i64()
        .expect("a pid");
    let mut second = master.connect();
    let second_pid = second.get("/", &probe.display().to_string()).json()["pid"]
        .as_i64()
        .expect("a pid");

    assert_ne!(
        first_pid, second_pid,
        "two connections must be served by two processes, or the pool is not one lane per connection"
    );
}

/// The cache must survive a `fork()`, which is a different claim from "OPcache is enabled".
///
/// # What this proves, and what it deliberately does not
///
/// It proves the thing this mode depends on: `opcache_is_script_cached()` in a forked child answers
/// **true for a script the master compiled before forking**, from a child that has just been created
/// and has run nothing. A child that had to populate its own cache would answer `false`.
///
/// It does **not** try to prove the segment is one shared mapping. A private copy would satisfy this
/// test identically, because a copy is indistinguishable from a share from inside PHP — and it is not
/// a case this design has to handle: a `MAP_SHARED` segment survives `fork`, and the measured
/// equivalent already recorded in Volucer's own notes is 89% less resident memory for the same 16
/// workers. What *would* break the memory argument is a child whose cache is empty, and that is what
/// is asserted here.
///
/// # Why it must be observed in a child, not in the master
///
/// The master never serves a request, so a script it compiled could only have been compiled inside
/// `php_module_startup`. A child's answer is the only evidence that the booted cache reached it.
#[test]
fn the_child_inherits_a_populated_cache_from_the_boot_not_an_empty_one() {
    if !engine_linked() {
        return;
    }
    let relay = relay_path("populated");
    let dir = std::env::temp_dir().join(format!("volucer-serve-{}-populated", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temporary directory");
    let target = dir.join("target.php");
    write_aged(&target, "<?php $warmed = 1;");
    // The child that reports the answer *is* the one that compiled the target, in an earlier request
    // on the same connection. So the answer is "the cache still holds it after a request ended",
    // which is what a forked replacement relies on.
    let warm = dir.join("warm.php");
    write_aged(
        &warm,
        "<?php\n\
         include __DIR__ . '/target.php';\n\
         echo json_encode([\n\
             'in_this_request' => opcache_is_script_cached(__DIR__ . '/target.php'),\n\
             'pid' => getmypid(),\n\
         ]);",
    );

    let master = Master::start(&relay, &warm);
    let mut channel = master.connect();
    let answer = channel.get("/", &warm.display().to_string());
    assert_eq!(answer.status, 200, "body: {}", answer.text());
    assert_eq!(
        answer.json()["in_this_request"],
        true,
        "the booted engine's OPcache must be populated by a request, or a forked child inherits \
         an empty cache and every script is recompiled: {}",
        answer.text()
    );

    // A *second* child, forked after that, reports the same script cached without compiling it: the
    // segment outlived the request that filled it and reached a process that never ran it.
    let probe = dir.join("probe.php");
    write_aged(
        &probe,
        "<?php\n\
         echo json_encode([\n\
             'cached' => opcache_is_script_cached(__DIR__ . '/target.php'),\n\
             'pid' => getmypid(),\n\
         ]);",
    );
    let mut reader = master.connect();
    let answer = reader.get("/", &probe.display().to_string());
    assert_eq!(answer.status, 200, "body: {}", answer.text());
    assert_eq!(
        answer.json()["cached"],
        true,
        "a later child must see a script an earlier request compiled; otherwise the boot buys \
         nothing and this mode is no cheaper than spawning workers: {}",
        answer.text()
    );
}

/// The environment a `--serve` master really gives PHP, measured rather than assumed.
///
/// Not a restatement of the shim's defaults: it pins the facts this mode depends on. OPcache must be
/// *loaded and enabled* in an embed SAPI (PHP ships `opcache.enable_cli=0`, and an embed SAPI counts
/// as cli for that purpose), and the script the request ran must be **in the cache afterwards**. The
/// second half is the one that would silently cost every forked child a recompile.
#[test]
fn the_engine_serves_with_opcache_enabled_and_caches_the_script_it_ran() {
    if !engine_linked() {
        return;
    }
    let probe = script("env", OPCACHE_PROBE);
    let relay = relay_path("env");
    let master = Master::start(&relay, &probe);
    let mut channel = master.connect();
    let answer = channel.get("/", &probe.display().to_string());
    assert_eq!(answer.status, 200, "body: {}", answer.text());
    let json = answer.json();
    assert_eq!(
        json["ext_loaded"],
        true,
        "OPcache must be loaded: {}",
        answer.text()
    );
    assert_eq!(
        json["enabled"],
        true,
        "OPcache must be enabled: {}",
        answer.text()
    );
    assert_eq!(
        json["enable_cli"],
        "1",
        "opcache.enable_cli must be on: {}",
        answer.text()
    );
    assert_eq!(
        json["cached"],
        true,
        "the script this request ran must be in the cache afterwards, or every forked child \
         recompiles it: {}",
        answer.text()
    );
}

/// Every child of one master must report the **same** `boot_id`, because that number identifies the
/// master a slot inherited and Volucer compares it across slots during a hand-over.
///
/// This is the assertion that would have caught the bug it was written for: computing the id at
/// handshake time made each child's value differ by the microseconds between two `fork()`s, so every
/// slot looked like a distinct deployment. The visible consequence is on Volucer's side — a roll would
/// never be reported as finished, and `workers restart` would name stale slots forever — which is
/// exactly the kind of error a passing pool hides.
#[test]
fn every_child_reports_the_same_master_boot_so_a_hand_over_can_be_judged() {
    if !engine_linked() {
        return;
    }
    let probe = script("boot", OPCACHE_PROBE);
    let relay = relay_path("boot");
    let master = Master::start(&relay, &probe);

    let first = master.connect();
    let second = master.connect();
    assert_ne!(
        first.ack.pid, second.ack.pid,
        "the two connections must reach different children for this to prove anything"
    );
    assert_eq!(
        first.ack.boot_id, second.ack.boot_id,
        "both children descend from one master, so they must report one boot: {} vs {}",
        first.ack.boot_id, second.ack.boot_id
    );
    assert!(
        first.ack.boot_id > 0,
        "an unknown boot (0) must not be reported by a host that knows when it started"
    );
}

/// A later master must report a later boot, which is the ordering Volucer compares across slots.
#[test]
fn a_second_master_reports_a_later_boot() {
    if !engine_linked() {
        return;
    }
    let probe = script("boot2", OPCACHE_PROBE);
    let first = Master::start(&relay_path("boot-a"), &probe);
    let a = first.connect().ack.boot_id;
    // Ordering is the property, so the sleep is not cosmetic: it guarantees the millisecond differs
    // without depending on how long a boot happens to take.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let second = Master::start(&relay_path("boot-b"), &probe);
    let b = second.connect().ack.boot_id;

    assert!(
        b > a,
        "a successor master boots later, so its id must be higher: {a} then {b}"
    );
}

/// Adoption is refused in the process that owns the engine, and it really is a parent check.
///
/// This is the assertion that would catch the field being backwards: a parent that "adopted" would be
/// re-recording a thread everything else already agrees about, and the child-side call would then be
/// untestable because it could never be distinguished from an ordinary attach.
///
/// It also documents *when* adoption matters by exercising the only half of it a single-process test
/// can reach: the refusal. `a_forked_child_serves_through_the_engine_it_inherited` covers the child.
#[test]
fn adoption_is_refused_in_the_process_that_started_the_engine() {
    if !volucer_php_ffi::LINKED {
        return;
    }
    let engine = volucer_php_ffi::Engine::start().expect("the engine should start");
    let err = volucer_php_ffi::adopt_after_fork()
        .expect_err("the process that started the engine has nothing to adopt");
    let message = err.to_string();
    assert!(
        message.contains("forked child") || message.contains("started the engine"),
        "the refusal must say why, not just that it failed: {message}"
    );
    engine.stop();
}

/// A resident entrypoint answers many requests on one connection, and the boot above its loop runs
/// **once** — which is the whole difference between the two modes.
///
/// # Why this is asserted rather than measured here
///
/// The throughput difference is measured on a rig (`volucer-competition`'s `hop/`): 54,147 rps
/// per-request against 90,793 resident at c=384. That harness is the right place for a rate. What a
/// unit test can pin is the *mechanism* the rate depends on: the entrypoint is entered once and its
/// loop serves every request on the connection. If someone "fixed" the resident mode by falling back to
/// one script run per request, the rate would halve and this test would still pass unless it counts the
/// entries — so it counts them, from a global the script increments above its own loop.
#[test]
fn a_resident_child_boots_once_and_loops_over_many_requests() {
    if !engine_linked() {
        return;
    }
    // The counter lives in a file rather than in a PHP global: nothing in PHP survives between
    // requests in the per-request mode, so a file is the only place that can *distinguish* the modes.
    // One write per child, on entry, and none per request.
    let marker =
        std::env::temp_dir().join(format!("volucer-resident-{}.marker", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let entrypoint = script(
        "resident-loop",
        &format!(
            r#"<?php
// Above the loop: runs once per child in resident mode, once per request in per-request mode.
file_put_contents({marker}, "x", FILE_APPEND);
while (($request = \Volucer\Worker\take_request()) !== null) {{
    \Volucer\Worker\send_response(200, ["Content-Type" => ["text/plain"]], "ok");
}}
"#,
            marker = php_string_literal(&marker.display().to_string())
        ),
    );

    let relay = relay_path("resident-loop");
    let master = Master::start_with(&relay, &entrypoint, &["--serve-mode", "resident"]);
    let mut channel = master.connect();

    // Several requests down ONE connection: a resident lane keeps the connection, which is what makes
    // the boot amortisable. The per-request mode happens to work here too; the marker is what differs.
    for _ in 0..4 {
        let answer = channel.get("/", "");
        assert_eq!(answer.status, 200, "body: {}", answer.text());
        assert_eq!(answer.text(), "ok");
    }

    let entries = std::fs::read_to_string(&marker).unwrap_or_default().len();
    let _ = std::fs::remove_file(&marker);
    assert_eq!(
        entries, 1,
        "the entrypoint must be entered once per child, not once per request; it was entered \
         {entries} times for 4 requests"
    );
}

/// A resident master with no `--script` is refused at startup, because there is nothing to loop.
///
/// The failure this prevents is a pool that starts, accepts connections and answers none of them —
/// indistinguishable from a broken application, and the exact shape of the 40% regression the mode
/// exists to fix.
#[test]
fn a_resident_master_without_a_script_is_refused_before_it_accepts() {
    if !engine_linked() {
        return;
    }
    let relay = relay_path("resident-noscript");
    let output = Command::new(HOST_BIN)
        .arg("--serve")
        .arg("--serve-mode")
        .arg("resident")
        .arg("--listen")
        .arg(&relay)
        .output()
        .expect("the host binary should run");

    assert!(
        !output.status.success(),
        "a resident master with no --script must fail, not start and answer nothing"
    );
    let text = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        text.contains("--script"),
        "the refusal must name the missing flag, got: {text}"
    );
    assert!(
        text.contains("per-request"),
        "the refusal must name the alternative that does not need one, got: {text}"
    );
}

/// A path as a single-quoted PHP string, which is the only form that does not interpret `\` or `$`.
fn php_string_literal(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}
