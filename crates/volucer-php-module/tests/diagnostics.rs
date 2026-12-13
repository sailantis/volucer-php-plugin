//! Prove the diagnostics an operator actually needs are present, rather than only described.
//!
//! Two defects lived here, and both were invisible because nothing asserted on them:
//!
//! 1. **The request log was empty by default.** `vphp_request_log` is documented as "PHP's own
//!    error-log lines produced during this request", and with PHP's compiled-in `log_errors=0`
//!    nothing ever reached it. A host that had not been told to set `log_errors` got no diagnostics
//!    at all, and the warning was rendered into the body instead.
//!
//! 2. **A startup failure was written into a response body.** A shared extension that fails during
//!    module startup is *displayed* under PHP's defaults, "displayed" means `ub_write` for a SAPI, and
//!    no request is open at that moment -- so the text landed in the body of the *next* request, as
//!    HTML, in a 200. An operator saw a page with a warning glued to it and no way to tell which
//!    request caused it.
//!
//! The fix is a seeded ini (see `VPHP_INI_DEFAULTS` in the shim) plus a registry check at startup.
//! These tests hold both down.
//!
//! # Why subprocesses
//!
//! The engine is one per process and cannot be started twice or restarted after a refused start, so a
//! test that wants a *different* ini needs a different process. Same shape and same reason as
//! `extension_crash.rs` and `stop.rs`.

use std::path::PathBuf;
use std::process::Command;

/// Set in the child: which scenario to run.
const CHILD_SCENARIO: &str = "VOLUCER_DIAGNOSTICS_SCENARIO";

/// The child half. Returns `Some(())` in the parent, and never in the child -- the child always exits.
fn run_child() -> Option<()> {
    let scenario = std::env::var(CHILD_SCENARIO).ok()?;

    // Every scenario here needs a real interpreter, and this is the guard that makes the plain `CI`
    // job skip instead of failing while an engine job (which sets `VOLUCER_REQUIRE_PHP=1`) fails
    // rather than skipping. It was missing at first, and CI found it: on the stub build
    // `set_ini_entries` returns `-1`, so the panic read as "empty ini is rejected" rather than "no
    // engine here" â€” a locally invisible failure, because a developer's machine always has one.
    if !volucer_php_ffi::LINKED {
        volucer_php_ffi::require_engine_or_skip("this build has no PHP engine");
        // Printed to **stdout**, because that is what the parent inspects. A skip on stderr is
        // invisible to it and the parent then reports "no LOG line" -- which is what happened when
        // this first went to `eprintln!`.
        println!("skipped: this build has no PHP engine");
        std::process::exit(0);
    }

    let dir = std::env::temp_dir().join(format!("volucer-diag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");

    match scenario.as_str() {
        // **The one that used to be silent.** No host ini at all, so the shim's own defaults are all
        // there is: a warning must still arrive in the response log.
        "request_log" => {
            volucer_php_ffi::Engine::set_ini_entries("").expect("empty ini is accepted");
            let engine = volucer_php_ffi::Engine::start().expect("engine starts");
            let thread = engine.attach().expect("attach");
            let script = dir.join("warning.php");
            std::fs::write(
                &script,
                "<?php\ntrigger_error('a distinctive warning', E_USER_WARNING);\necho 'ok';\n",
            )
            .expect("script");
            let response = thread
                .execute(
                    &script,
                    &volucer_php_ffi::Request {
                        method: "GET",
                        uri: "/warning.php",
                        query_string: "",
                        content_type: None,
                        cookie: None,
                        body: b"",
                        server: vec![],
                        timeout: Some(10),
                    },
                )
                .expect("request runs");
            println!("LOG:{:?}", response.log);
            println!("BODY:{:?}", String::from_utf8_lossy(&response.body));
            drop(thread);
            engine.stop();
        }

        // **The one that used to refuse nothing.** An extension that is declared and does not load
        // must fail the start, naming it, instead of leaving the engine running.
        "mismatched_extension" => {
            let ext_dir = PathBuf::from(std::env::var_os("VOLUCER_DIAG_EXT_DIR").expect("ext dir"));
            let name = std::env::var("VOLUCER_DIAG_EXT_NAME").expect("ext name");
            volucer_php_ffi::Engine::set_ini_entries(&format!(
                "extension_dir={}\nextension={name}\n",
                ext_dir.display()
            ))
            .expect("ini accepted");
            match volucer_php_ffi::Engine::start() {
                Ok(engine) => {
                    eprintln!("the engine started despite {name} not loading");
                    engine.stop();
                    std::process::exit(4);
                }
                Err(err) => {
                    println!("ERR:{err}");
                    // The engine must not be left running behind a refused start: a later `start` in
                    // this process has to be able to try again.
                    match volucer_php_ffi::Engine::start() {
                        Ok(engine) => {
                            println!("RESTART:ok");
                            engine.stop();
                        }
                        Err(second) => println!("RESTART:{second}"),
                    }
                }
            }
        }

        // A declared extension that *does* load must not be reported as missing: a false positive here
        // would make the check unusable. Uses an extension the SDK ships.
        "loaded_extension" => {
            let ext_dir = PathBuf::from(std::env::var_os("VOLUCER_DIAG_EXT_DIR").expect("ext dir"));
            let name = std::env::var("VOLUCER_DIAG_EXT_NAME").expect("ext name");
            volucer_php_ffi::Engine::set_ini_entries(&format!(
                "extension_dir={}\nextension={name}\n",
                ext_dir.display()
            ))
            .expect("ini accepted");
            match volucer_php_ffi::Engine::start() {
                Ok(engine) => {
                    println!("STARTED");
                    // A healthy start must produce no lifecycle noise: a diagnostic that fires on a
                    // working configuration is one an operator learns to ignore.
                    println!("LIFECYCLE:{:?}", volucer_php_ffi::Engine::lifecycle_log());
                    engine.stop();
                }
                Err(err) => {
                    eprintln!("the engine refused a working extension: {err}");
                    std::process::exit(5);
                }
            }
        }

        // The engine's own account of what it did, read *after* the stop -- the only moment a
        // supervisor can ask, and the case PHP's own log cannot answer because a clean shutdown
        // reports nothing at all.
        "report" => {
            let engine = volucer_php_ffi::Engine::start().expect("engine starts");
            println!(
                "BEFORE:{}",
                volucer_php_ffi::Engine::lifecycle_report().trim_end()
            );
            drop(engine.attach().expect("attach"));
            engine.stop();
            println!(
                "AFTER:{}",
                volucer_php_ffi::Engine::lifecycle_report().trim_end()
            );
        }

        other => {
            eprintln!("unknown scenario {other}");
            std::process::exit(6);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
    Some(())
}
/// The parent's view of one child run.
struct Child {
    status: Option<i32>,
    /// The signal that ended the child, when it did. `status` is `None` in that case, and
    /// "exited with a non-zero code" and "was killed by SIGSEGV" are different facts — the first
    /// says the child chose to fail, the second says something crashed. Reporting only the exit
    /// code made a macOS crash read as an assertion about the wrong thing for two runs.
    signal: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Child {
    /// A one-line account of how the child ended, for an assertion message.
    fn ending(&self) -> String {
        match (self.status, self.signal) {
            (Some(code), _) => format!("exited with code {code}"),
            (None, Some(signal)) => format!("was killed by signal {signal}"),
            (None, None) => "ended with an unknown status".to_string(),
        }
    }

    /// Whether the child reported that it could not run, rather than running.
    ///
    /// Matched against both streams because libtest's capture moves a child's prints around; the
    /// parent must never read "the marker is missing" as "the behaviour is missing".
    fn skipped(&self) -> bool {
        self.stdout.contains("skipped:") || self.stderr.contains("skipped:")
    }

    /// Everything printed after `marker`, to the end of the child's output.
    ///
    /// Needed for a multi-line value â€” the lifecycle report is one line per event â€” where
    /// [`marker`](Self::marker) would return only the first line and the assertion would then be
    /// looking at the wrong half of a correct report.
    fn tail(&self, marker: &str) -> Option<&str> {
        let at = self.stdout.find(marker)? + marker.len();
        Some(&self.stdout[at..])
    }

    /// The value printed after `marker` in the child's output.
    ///
    /// Searched by substring rather than line: libtest prefixes the child's captured output with
    /// `test the_child_runs_one_scenario ... `, so a `starts_with` check never matches. Measured the
    /// hard way -- the first version of this file did exactly that and reported "no LOG line" while
    /// the LOG line was right there in the message.
    fn marker(&self, marker: &str) -> Option<&str> {
        let at = self.stdout.find(marker)? + marker.len();
        let rest = &self.stdout[at..];
        Some(rest.split('\n').next().unwrap_or(""))
    }
}

fn run(scenario: &str, env: &[(&str, &str)]) -> Child {
    if run_child().is_some() {
        panic!("this is the parent; the child is a separate process");
    }
    let mut command = Command::new(std::env::current_exe().expect("the test binary"));
    // Exactly one test by name, so the child does not start a second engine from a second test.
    command
        .args([
            "--exact",
            "the_child_runs_one_scenario",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_SCENARIO, scenario)
        .env_remove("VOLUCER_REQUIRE_PHP");
    for (key, value) in env {
        command.env(key, value);
    }
    // See `restart.rs`'s `malloc_check_env`: the scenario that restarts the engine reads memory a
    // previous shutdown freed, and without this the fault lands about one run in three — which reads
    // as flakiness rather than as the bug it is. `MallocScribble` overwrites freed blocks so the
    // stale read is either deterministic or an abort that names the structure.
    if cfg!(target_os = "macos") {
        command.env("MallocScribble", "1");
        command.env("MallocErrorAbort", "1");
    }
    let output = command.output().expect("the child runs");
    Child {
        status: output.status.code(),
        signal: signal_of(&output.status),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The signal that ended a child, on Unix. `ExitStatus::code()` is `None` for a signalled process,
/// so without this a crash and a deliberate `exit(4)` are indistinguishable in an assertion message.
#[cfg(unix)]
fn signal_of(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn signal_of(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// The entry point every child process is spawned into.
///
/// The name is arbitrary; what matters is that the parent asks for exactly this one test, because a
/// child that ran the whole file would start a second engine and fail for an unrelated reason. That
/// mistake is recorded in `extension_crash.rs`, which learned it the hard way.
#[test]
fn the_child_runs_one_scenario() {
    if run_child().is_none() {
        // In the parent this test is a no-op; the cases below do the work.
    }
}

/// A warning reaches the request log with **no** host ini.
///
/// This is the regression test for `log_errors=0`. Before the seeded default the assertion on the log
/// failed and the warning was in the body, which is exactly what the `BODY:` line here records.
#[test]
fn a_warning_reaches_the_request_log_without_any_host_ini() {
    let child = run("request_log", &[]);
    if child.skipped() {
        volucer_php_ffi::require_engine_or_skip("the child had no engine");
        return;
    }
    assert_eq!(
        child.status,
        Some(0),
        "child {}:\n{}\n{}",
        child.ending(),
        child.stdout,
        child.stderr
    );
    let log_line = child
        .marker("LOG:")
        .unwrap_or_else(|| panic!("no LOG line in:\n{}", child.stdout));
    assert!(
        log_line.contains("a distinctive warning"),
        "the warning must reach the log with no host ini: {log_line}"
    );
    assert!(
        log_line.contains("Warning"),
        "the log line must say what kind of message it was: {log_line}"
    );
}

/// An extension that is declared and does not load fails the start, and names itself.
#[test]
fn a_declared_extension_that_did_not_load_refuses_the_start() {
    let Some((dir, name)) = mismatch_extension() else {
        return;
    };
    let dir = dir.display().to_string();
    let child = run(
        "mismatched_extension",
        &[
            ("VOLUCER_DIAG_EXT_DIR", &dir),
            ("VOLUCER_DIAG_EXT_NAME", &name),
        ],
    );
    if child.skipped() {
        volucer_php_ffi::require_engine_or_skip("the child had no engine");
        return;
    }
    assert_eq!(
        child.status,
        Some(0),
        "the child must report the refusal rather than ending abnormally (it {}):\n{}\n{}",
        child.ending(),
        child.stdout,
        child.stderr
    );
    let err = child
        .marker("ERR:")
        .unwrap_or_else(|| panic!("the start was not refused:\n{}", child.stdout));
    assert!(
        err.contains(&name),
        "the error must name the extension that failed, got {err}"
    );
    // PHP's own sentence is what distinguishes a wrong module API from a missing file, so it has to
    // survive into the error rather than being replaced by a generic message.
    assert!(
        err.contains("module API") || err.contains("Unable to load") || err.contains("initialize"),
        "PHP's explanation must reach the error, got {err}"
    );
    // A refused start must leave nothing running, or the process can never start an engine again.
    let restart = child
        .marker("RESTART:")
        .unwrap_or_else(|| panic!("no restart line in:\n{}", child.stdout));
    assert!(
        !restart.contains("already running"),
        "a refused start must not leave an engine running: {restart}"
    );
}

/// The engine's own lifecycle report says what started and what stopped.
///
/// This is the half PHP cannot answer. When a shutdown goes well PHP reports nothing at all, so "no
/// news" and "the stop never ran" look identical; the report is what distinguishes them.
#[test]
fn the_lifecycle_report_says_what_started_and_what_stopped() {
    let child = run("report", &[]);
    if child.skipped() {
        volucer_php_ffi::require_engine_or_skip("the child had no engine");
        return;
    }
    assert_eq!(
        child.status,
        Some(0),
        "child {}:\n{}\n{}",
        child.ending(),
        child.stdout,
        child.stderr
    );

    let before = child
        .marker("BEFORE:")
        .unwrap_or_else(|| panic!("no BEFORE line in:\n{}", child.stdout));
    assert!(
        before.contains("started php"),
        "the report must record the start: {before}"
    );
    assert!(
        before.contains("modules loaded"),
        "the report must say how many modules came up: {before}"
    );
    assert!(
        !before.contains("stopped"),
        "nothing has stopped yet at that point: {before}"
    );

    // Read after `stop`, which is the moment that matters: the buffer is not cleared by shutting
    // down, so one reading carries the whole story.
    //
    // `tail` rather than `marker`: the report is several lines, and `marker` stops at the first one.
    // That is how this assertion first failed â€” on a correct report whose second line was the stop.
    let after = child
        .tail("AFTER:")
        .unwrap_or_else(|| panic!("no AFTER line in:\n{}", child.stdout));
    assert!(
        after.contains("stopped php"),
        "the report must record the stop: {after}"
    );
    assert!(
        after.contains("started php"),
        "the start must survive the stop, so one reading tells the whole story: {after}"
    );
    assert!(
        after.contains("shut down"),
        "the stop must say how many modules were shut down: {after}"
    );
}

/// An extension that *does* load is not reported as missing.
/// The check would be worse than nothing if it fired on a working configuration, and the name
/// normalisation here (a bare name, a `php_x.dll` spelling, a path) is where that could go wrong.
#[test]
fn a_declared_extension_that_loaded_is_not_refused() {
    let Some((dir, name)) = working_extension() else {
        return;
    };
    let child = run(
        "loaded_extension",
        &[
            ("VOLUCER_DIAG_EXT_DIR", &dir),
            ("VOLUCER_DIAG_EXT_NAME", &name),
        ],
    );
    if child.skipped() {
        volucer_php_ffi::require_engine_or_skip("the child had no engine");
        return;
    }
    assert_eq!(
        child.status,
        Some(0),
        "a working extension must not be refused (the child {}):\n{}\n{}",
        child.ending(),
        child.stdout,
        child.stderr
    );
    assert!(
        child.stdout.contains("STARTED"),
        "the engine must start with a working extension:\n{}",
        child.stdout
    );
    let lifecycle = child
        .marker("LIFECYCLE:")
        .unwrap_or_else(|| panic!("no LIFECYCLE line in:\n{}", child.stdout));
    assert_eq!(
        lifecycle, "\"\"",
        "a healthy start must report nothing, so a real problem stands out: {lifecycle}"
    );
}

/// The fixture whose only job is to be refused, and the name PHP knows it by.
///
/// Built by `build.rs` into `OUT_DIR` and published as a *file name*, because an absolute path in
/// `rustc-env` becomes part of cargo's fingerprint and a restored cache would point at a directory
/// that does not exist on this machine.
///
/// This replaced a search across the developer's own PHP trees for an extension built against a
/// different module API. That worked on one machine and skipped everywhere else â€” and a skip that
/// reports `ok` is the defect this repository keeps finding.
fn mismatch_extension() -> Option<(PathBuf, String)> {
    if !volucer_php_ffi::LINKED {
        volucer_php_ffi::require_engine_or_skip("this build has no engine");
        return None;
    }
    let dir = option_env!("OUT_DIR").map(PathBuf::from)?;
    let Some(name) = option_env!("VOLUCER_MISMATCH_EXTENSION") else {
        volucer_php_ffi::require_engine_or_skip(
            "the mismatch fixture was not built, so the refusal cannot be exercised",
        );
        return None;
    };
    if !dir.join(name).is_file() {
        volucer_php_ffi::require_engine_or_skip("the mismatch fixture is not on disk");
        return None;
    }
    // The name PHP registers, which is the fixture's own `volucer_mismatch`.
    Some((dir, "volucer_mismatch".to_string()))
}

/// An extension directory holding an extension that *does* load on this engine, and its name.
///
/// The probe fixture, which `build.rs` compiles against this SDK, rather than a search through the
/// SDK's own `ext/` directory. The search worked on Windows -- the `windows.php.net` devel pack ships
/// bundled extensions -- and failed in the engine job on Linux, where the embed build ships none:
/// "the SDK ships no extension directory".
///
/// A fixture is also the better test. "An extension that loads is not reported as missing" should not
/// depend on which optional extensions a vendor happened to bundle.
fn working_extension() -> Option<(String, String)> {
    if !volucer_php_ffi::LINKED {
        volucer_php_ffi::require_engine_or_skip("this build has no engine");
        return None;
    }
    let dir = option_env!("OUT_DIR").map(PathBuf::from)?;
    let Some(name) = option_env!("VOLUCER_PROBE_EXTENSION") else {
        volucer_php_ffi::require_engine_or_skip("the probe fixture was not built");
        return None;
    };
    if !dir.join(name).is_file() {
        volucer_php_ffi::require_engine_or_skip("the probe fixture is not on disk");
        return None;
    }
    Some((dir.display().to_string(), "volucer_probe".to_string()))
}
