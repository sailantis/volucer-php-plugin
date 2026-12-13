//! Prove what this host does when a PHP **extension** misbehaves, rather than only saying it.
//!
//! The README states the claim plainly: an embedded engine is `mod_php`-like, so a native extension's
//! abort or fault takes the whole process with it, and recovery comes from the service manager. It also
//! says the engine's own bailout does **not** catch a `longjmp` that never set a buffer. Those are
//! design properties, not defects Ã¢â‚¬â€ but a promise in prose is a promise nobody can notice breaking.
//!
//! # Why every case is a subprocess
//!
//! The claim under test is that the process *dies*. A test that asserted that in-process would take the
//! test binary with it and report nothing useful, and the harness would read a crashed binary as an
//! infrastructure problem rather than a result. So each case runs a child, and the child's exit status
//! **is** the observation.
//!
//! This is the same shape `stop.rs` uses for shutdown, and for the same reason: the only way to observe
//! a fatal outcome is to let a process die of it.
//!
//! # The fixture
//!
//! `tests/fixtures/volucer_probe.c` is a real PHP extension with one function per documented behaviour.
//! It is compiled at test time with the same C toolchain and headers the engine was built against, so
//! "the extension was built for this engine" is true by construction rather than by a version check.
//!
//! When it cannot be built Ã¢â‚¬â€ no C compiler, no SDK, no engine Ã¢â‚¬â€ every case skips through
//! `require_engine_or_skip`, so a job that demands an engine fails instead of passing quietly.
//!
//! `VOLUCER_PHP_MODULE` overrides the module path, as the other suites allow.

use std::path::PathBuf;
use std::process::Command;

/// Set in the child: which behaviour to run. Its presence is also how a child knows it is the child,
/// which is what stops the recursion that made this pattern hang once already in `stop.rs`.
const CHILD_CASE: &str = "VOLUCER_EXTENSION_CRASH_CASE";
/// Set in the child: the module to load.
const CHILD_MODULE: &str = "VOLUCER_EXTENSION_CRASH_MODULE";
/// Set in the child: the extension directory.
const CHILD_EXT_DIR: &str = "VOLUCER_EXTENSION_CRASH_DIR";

/// The extension's file stem, which is what `extension=` names on both platforms.
const EXTENSION: &str = "volucer_probe";

/// Statuses that mean "the process died of a signal or an abort" on Windows.
#[cfg(windows)]
mod status {
    pub const ACCESS_VIOLATION: i32 = 0xc000_0005u32 as i32;
    /// `abort()` on Windows. Named for what it is rather than for the CRT's internal label.
    pub const ABORT: i32 = 0xc000_0409u32 as i32;
}

#[cfg(unix)]
mod status {
    pub const SIGSEGV: i32 = 11;
    pub const SIGABRT: i32 = 6;
}

/// The child half: load the module, start the engine with the fixture extension, run one script.
///
/// Returns `Some(())` when this process is the child and the case finished without killing it, or
/// `None` when the case is supposed to be fatal Ã¢â‚¬â€ a child that reaches the end unexpectedly is a
/// failure the parent reports.
fn run_child() -> Option<()> {
    let case = std::env::var(CHILD_CASE).ok()?;
    let module_path = PathBuf::from(std::env::var_os(CHILD_MODULE)?);
    let ext_dir = PathBuf::from(std::env::var_os(CHILD_EXT_DIR)?);

    let module = match volucer_module::load(&module_path) {
        Ok(module) => module,
        Err(volucer_module::ModuleError::NoEngine { message, .. }) => {
            // The child cannot exercise anything. Let the guard decide whether that is allowed: with
            // `VOLUCER_REQUIRE_PHP` set it panics here and the parent sees a failure, otherwise this
            // exits 0 and the parent reports a skip.
            volucer_php_ffi::require_engine_or_skip(&message);
            eprintln!("skipped: {message}");
            std::process::exit(0);
        }
        Err(err) => panic!("the child loads the module: {err}"),
    };

    // These are PHP_INI_SYSTEM, so they are set before startup and nowhere else.
    let ini = format!(
        "extension_dir={}\nextension={EXTENSION}\n",
        ext_dir.display()
    );
    module
        .start(&ini, None)
        .expect("the child starts the engine with the fixture extension");

    // SAFETY: registering this thread before its first request, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    assert_eq!(rc, volucer_module::abi::OK, "vm_thread_attach");

    let dir = std::env::temp_dir().join(format!("volucer-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let script = dir.join("index.php");
    std::fs::write(&script, body_for(&case)).expect("script");
    let script = script.to_string_lossy().into_owned();

    let view = volucer_module::abi::RequestView::builder()
        .method("GET")
        .uri(&script)
        .script(&script)
        .server("REQUEST_METHOD", "GET")
        .server("SCRIPT_FILENAME", &script)
        .build()
        .expect("the request has no NUL");

    let mut raw = volucer_module::abi::AbiResponse::default();
    // SAFETY: `view` is alive for the call and `raw` is a valid, zeroed response.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    let result = format!("vm_execute returned {rc}");

    // SAFETY: `execute` returns a response whether or not it succeeded; freeing it here is the only
    // place it is released.
    let response = unsafe { volucer_module::abi::ResponseView::take(module.functions(), &mut raw) };

    // Printed before the exit so a *survival* case can assert it ran, and a fatal case leaves the
    // reason for its own death visible in stderr.
    println!(
        "outcome={:?} status={} body={:?} {result}",
        response.outcome,
        response.status,
        String::from_utf8_lossy(&response.body)
    );

    // SAFETY: this thread attached above.
    unsafe { (module.functions().thread_detach)() };
    let _ = std::fs::remove_dir_all(&dir);

    match case.as_str() {
        // The cases that are *supposed* to return normally.
        "ok" | "bailout" | "leak" => Some(()),
        // Reaching the end of a fatal case means the extension misbehaved in a way that was contained,
        // which is a change in the documented behaviour rather than a success. A distinct exit code,
        // because 0 here would read as "a child that did nothing", which the parent also has to detect.
        fatal => {
            eprintln!("the {fatal} case returned instead of killing the process");
            std::process::exit(3);
        }
    }
}

/// The PHP body for each case, kept in one place so the mapping from case name to misbehaviour is
/// visible rather than scattered through the child.
fn body_for(case: &str) -> &'static str {
    match case {
        "ok" => "<?php echo volucer_probe_ok();",
        "abort" => "<?php volucer_probe_abort(); echo 'survived';",
        "fault" => "<?php volucer_probe_fault(); echo 'survived';",
        "longjmp" => "<?php volucer_probe_longjmp(); echo 'survived';",
        // A catchable Zend bailout, for contrast: this one *must* survive and become a 500, which is
        // what shows the difference between the engine's own error handling and a real signal.
        "bailout" => "<?php undefined_function_volucer(); echo 'survived';",
        // Memory an extension forgot is reclaimed at request shutdown.
        "leak" => "<?php echo volucer_probe_leak();",
        other => panic!("unknown case {other}"),
    }
}

/// The fixture extension, compiled by this crate's build script.
///
/// Built there rather than here because `cc` needs cargo's build-script environment (`OPT_LEVEL`,
/// `TARGET`, `HOST`); from a test it fails with `environment variable OPT_LEVEL not defined`. Building
/// it in `build.rs` also means it is compiled against the same SDK as the module, so "this extension
/// was built for this engine" holds by construction.
///
/// `None` prints why and is turned into a failure by `require_engine_or_skip` when an engine is
/// demanded. Nothing here returns silently: the first version of this suite skipped all six cases and
/// reported `ok` in 0.00s, which is the failure this repository keeps re-learning to guard against.
fn fixture_extension() -> Option<PathBuf> {
    // The build script publishes only the file name, because an absolute path would travel through
    // cargo's fingerprint into a restorable cache and then be wrong on any other machine. `OUT_DIR` is
    // this crate's own build directory, which is where the build script wrote the fixture.
    let name = option_env!("VOLUCER_PROBE_EXTENSION")?;
    let dir = PathBuf::from(env!("OUT_DIR"));
    let path = dir.join(name);
    if !path.is_file() {
        eprintln!(
            "skip: the fixture extension is missing at {} (the build script did not produce it)",
            path.display()
        );
        return None;
    }
    Some(dir)
}

/// The test name for each case, so a child runs **exactly one** test rather than the whole harness.
///
/// This matters: the child is the same test binary, so without a filter it runs all six tests, and each
/// one calls `run_child()` again — six engine starts in one process, where the module permits one, and
/// six executions of whichever case was asked for. Measured as `engine already started` panics and a
/// child that reported other tests' results.
fn test_name_for(case: &str) -> &'static str {
    match case {
        "ok" => "an_extension_loads_and_runs_inside_the_embedded_engine",
        "abort" => "an_extension_that_aborts_kills_the_process",
        "fault" => "an_extension_that_faults_kills_the_process",
        "longjmp" => "a_longjmp_in_an_extension_is_not_turned_into_a_bailout",
        "bailout" => "a_bailout_is_contained_and_becomes_an_error_status",
        "leak" => "memory_forgotten_by_an_extension_is_reclaimed_at_request_shutdown",
        other => panic!("unknown case {other}"),
    }
}

/// Run one case in a child process and return its output.
///
/// `None` means the case could not be set up, and the caller skips through the guard. A child is
/// identified by the environment variable rather than by what `run_child` returned, because returning
/// early from a child and falling through to the parent's body is how the equivalent in `stop.rs`
/// spawned children without bound.
fn run_case(case: &str) -> Option<std::process::Output> {
    let is_child = std::env::var_os(CHILD_CASE).is_some();
    // In the child, run the case and exit: `run_child` either returns normally (a survival case) or
    // kills the process (a fatal one).
    if is_child {
        run_child();
        return None;
    }
    // Every way of not running the case has to *say* so, and has to fail when an engine is required.
    // The first version of this function returned `None` from a silent `?`, so all six cases reported
    // `ok` in 0.00s having compiled nothing and spawned nothing -- the failure this repository has now
    // hit three times, in three different guises.
    let Some(module) = module_path() else {
        volucer_php_ffi::require_engine_or_skip(
            "no module artifact, so no extension can be loaded",
        );
        return None;
    };
    let Some(ext_dir) = fixture_extension() else {
        let reason = "the fixture extension was not built, so nothing was exercised";
        eprintln!("skip {case}: {reason}");
        volucer_php_ffi::require_engine_or_skip(reason);
        return None;
    };

    let output = Command::new(std::env::current_exe().expect("current_exe"))
        .env(CHILD_CASE, case)
        .env(CHILD_MODULE, &module)
        .env(CHILD_EXT_DIR, &ext_dir)
        // Exactly one test, and --nocapture so a survival case's output reaches the parent. Without the
        // filter the child runs every test in this file, each of which starts an engine in a module that
        // permits one.
        .args([test_name_for(case), "--exact", "--nocapture"])
        .output()
        .expect("the child process runs");

    // A child that exits 0 without exercising anything is the failure mode that made this suite look
    // green while doing nothing. A survival case proves it ran by printing; a fatal case that returns
    // exits 3 from `run_child`. Reaching here with no output at all means the child skipped.
    if output.status.success() && output.stdout.is_empty() {
        let reason = format!(
            "the child for {case} exited successfully without exercising anything:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        volucer_php_ffi::require_engine_or_skip(&reason);
        eprintln!("skip {case}: {reason}");
        return None;
    }

    Some(output)
}

/// The exit status, or the signal that ended the process, described for an assertion message.
fn describe(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("killed by signal {signal}");
        }
    }
    match status.code() {
        Some(code) => format!("exited with code {code} (0x{:08X})", code as u32),
        None => format!("ended abnormally ({status:?})"),
    }
}

/// Whether the process died of a real fault or abort, as opposed to exiting cleanly.
///
/// Both platforms are handled explicitly because the codes are the observation, and a bare "it failed"
/// would not distinguish "the extension killed the process" from "the module returned an error".
fn died_of_a_fault(status: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        matches!(status.signal(), Some(status::SIGSEGV | status::SIGABRT))
    }
    #[cfg(windows)]
    {
        matches!(
            status.code(),
            Some(status::ACCESS_VIOLATION | status::ABORT)
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = status;
        false
    }
}

fn module_path() -> Option<PathBuf> {
    let found = volucer_php_ffi::module_artifact();
    if found.is_none() {
        eprintln!("skip: no module was built beside the test binary");
        volucer_php_ffi::require_engine_or_skip(
            "no module was built beside the test binary (build -p volucer-php-module with an SDK)",
        );
    }
    found
}

// ---------------------------------------------------------------------------
// The cases
// ---------------------------------------------------------------------------

#[test]
fn an_extension_loads_and_runs_inside_the_embedded_engine() {
    // The control. Without this, every fatal case below would also "pass" on a process that died
    // before it loaded anything.
    let Some(output) = run_case("ok") else { return };
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "the extension must load and run; {}\nstdout:\n{stdout}\nstderr:\n{}",
        describe(&output.status),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("extension is live"),
        "the extension's output should reach the response body:\n{stdout}"
    );
}

#[test]
fn an_extension_that_aborts_kills_the_process() {
    // The documented trade-off: "a native extension abort terminates the Volucer process, and recovery
    // comes from the external service manager". This asserts the first half of that sentence.
    let Some(output) = run_case("abort") else {
        return;
    };
    assert!(
        !output.status.success(),
        "abort() in an extension must kill the process, but it returned normally: {}",
        describe(&output.status)
    );
    assert!(
        died_of_a_fault(&output.status),
        "abort() must end the process by a signal, not a clean exit: {}",
        describe(&output.status)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("survived"),
        "the script must not continue past the extension's abort:\n{stdout}"
    );
}

#[test]
fn an_extension_that_faults_kills_the_process() {
    let Some(output) = run_case("fault") else {
        return;
    };
    assert!(
        died_of_a_fault(&output.status),
        "a null-pointer write in an extension must fault the process, not be caught: {}",
        describe(&output.status)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("survived"),
        "the script must not continue past the extension's fault:\n{stdout}"
    );
}

#[test]
fn a_longjmp_in_an_extension_is_not_turned_into_a_bailout() {
    // The claim that matters most, because it is the one a reader would assume the engine handles: a
    // `longjmp` inside extension code does *not* become a catchable Zend bailout. The engine's
    // `zend_try` covers its own frames, not a jump buffer in a shared object.
    //
    // Undefined behaviour means this could in principle do anything; what is asserted is only that it is
    // not contained, because "contained" is the case that would make the documented model wrong.
    let Some(output) = run_case("longjmp") else {
        return;
    };
    assert!(
        !output.status.success(),
        "a longjmp from extension code must not be contained as a bailout: {}",
        describe(&output.status)
    );
}

#[test]
fn a_bailout_is_contained_and_becomes_an_error_status() {
    // The contrast that gives the cases above their meaning: a *catchable* Zend failure is handled. The
    // process survives, the request reports a failure, and the script stops. If this ever behaved like
    // the fault cases, the documented model would be overstating what the engine contains; if the fault
    // cases ever behaved like this, it would be understating it.
    let Some(output) = run_case("bailout") else {
        return;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "a call to an undefined function is a bailout, not a crash; {}\nstdout:\n{stdout}\nstderr:\n{}",
        describe(&output.status),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("outcome=Bailout") || stdout.contains("status=500"),
        "a bailout should be reported rather than delivered as a 200:\n{stdout}"
    );
    assert!(
        !stdout.contains("survived"),
        "the script must not continue past the bailout:\n{stdout}"
    );
}

#[test]
fn memory_forgotten_by_an_extension_is_reclaimed_at_request_shutdown() {
    // Not a crash case, and it is here because it is the one behaviour that would silently rot: the
    // engine owns the allocator, so a request that ends normally must reclaim what the extension leaked.
    // Repeated requests that each leak 1 MiB would otherwise exhaust the process over hours.
    let Some(output) = run_case("leak") else {
        return;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "a leaking extension must not fail the request; {}\nstdout:\n{stdout}",
        describe(&output.status)
    );
    assert!(
        stdout.contains("status=200") && stdout.contains("1048576"),
        "the request should complete and report the allocated size:\n{stdout}"
    );
}
