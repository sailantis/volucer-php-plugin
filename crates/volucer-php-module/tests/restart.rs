//! Prove the documented recovery model, end to end.
//!
//! The README says recovery is **process-level**: a native extension's fault takes the process down and
//! a supervisor starts a new one. It also says the module itself may be started, stopped and started
//! again in one process. Both are promises, and until this file existed neither was checked:
//!
//! - nothing ever started the engine twice in one process, so "safe to call twice" was untested;
//! - nothing ever started a **fresh** process *after* one died of a fault, so the recovery story was
//!   prose. The crash suite proves a fault kills the process; this proves the next process is healthy,
//!   which is the half a supervisor depends on.
//!
//! # Two shapes in one file
//!
//! `restart` is the in-process lifecycle: start, request, stop, start, request, stop. It matters because
//! a host that recycles its engine rather than its process would otherwise discover a stale handle at
//! the worst possible moment.
//!
//! `recover` is the supervisor's view: a child dies of a fault, then a second child starts, serves and
//! stops cleanly. What it rules out is state that outlives a process — a lock file, a temp directory, a
//! half-written socket — because the second child would then fail for a reason that has nothing to do
//! with PHP.
//!
//! `VOLUCER_PHP_MODULE` overrides the artifact path, as the other suites allow.

use std::path::PathBuf;
use std::process::Command;

/// Set in the child: which shape to run. Its presence is also how a child knows it is the child, which
/// is what stops the unbounded recursion `stop.rs` was written to avoid.
const CHILD_SCENARIO: &str = "VOLUCER_RESTART_SCENARIO";
/// Set in the child: the module to load.
const CHILD_MODULE: &str = "VOLUCER_RESTART_MODULE";
/// Set in the child `recover` case: the fixture extension's directory and name.
const CHILD_EXT_DIR: &str = "VOLUCER_RESTART_EXT_DIR";
const CHILD_EXT_NAME: &str = "VOLUCER_RESTART_EXT_NAME";

/// The child half. Returns `Some(())` only in the parent.
fn run_child() -> Option<()> {
    let scenario = std::env::var(CHILD_SCENARIO).ok()?;
    let module_path = PathBuf::from(std::env::var_os(CHILD_MODULE)?);

    let module = match volucer_module::load(&module_path) {
        Ok(module) => module,
        Err(volucer_module::ModuleError::NoEngine { message, .. }) => {
            volucer_php_ffi::require_engine_or_skip(&message);
            // On **stdout**: that is the stream the parent inspects, and a skip on stderr reads there
            // as "the child produced no marker", which is a different and misleading failure.
            println!("skipped: {message}");
            std::process::exit(0);
        }
        Err(err) => panic!("the child loads the module: {err}"),
    };

    let dir = std::env::temp_dir().join(format!("volucer-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");

    match scenario.as_str() {
        "restart" => {
            // Two complete lifecycles in one process. The ABI documents `vm_stop` as safe to call when
            // never started and safe to call twice, and a module started and stopped as startable
            // again; this is the only test that exercises the second half of that sentence.
            for round in 1..=2 {
                // The ini is re-read on each start, so the extension directory is re-applied: a stale
                // ini surviving a stop would be a defect of its own.
                module.start("", None).expect("the engine starts");
                let body = serve_timed(&module, &dir, round);
                module.stop().expect("the engine stops");
                println!("ROUND {round}: {body}");
            }
        }

        // The supervisor's view, child one: die of a fault, the way a broken extension does.
        "crash" => {
            let ext_dir = PathBuf::from(std::env::var_os(CHILD_EXT_DIR).expect("ext dir"));
            let name = std::env::var(CHILD_EXT_NAME).expect("ext name");
            let ini = format!("extension_dir={}\nextension={name}\n", ext_dir.display());
            module.start(&ini, None).expect("the engine starts");
            let script = write_script(&dir, "fault.php", "<?php volucer_probe_fault();");
            // Unreachable: the fault takes the process with it. If it returns, the documented crash
            // model has changed and the parent must hear about it rather than read a clean exit as a
            // successful crash.
            execute(&module, &script);
            println!("the fault returned instead of killing the process");
            std::process::exit(3);
        }

        // The supervisor's view, child two: a fresh process must be healthy.
        "after_crash" => {
            module.start("", None).expect("the engine starts");
            let body = serve(&module, &dir, 1);
            module.stop().expect("the engine stops");
            println!("HEALTHY: {body}");
        }

        other => {
            eprintln!("unknown scenario {other}");
            std::process::exit(6);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
    Some(())
}

/// Attach, run one script, detach. Returns what the script printed.
fn serve(module: &volucer_module::LoadedModule, dir: &std::path::Path, round: u32) -> String {
    // SAFETY: registering this thread before its first request, as the ABI requires. Detached again
    // before the next round, so a second `vm_start` does not inherit a registered thread.
    let rc = unsafe { (module.functions().thread_attach)() };
    assert_eq!(
        rc,
        volucer_module::abi::OK,
        "vm_thread_attach refused round {round}, which means no engine is running: a start that \
         silently did nothing looks exactly like this"
    );
    let script = write_script(
        dir,
        &format!("round{round}.php"),
        &format!("<?php echo 'round {round}';"),
    );
    let body = execute(module, &script);
    // SAFETY: this thread attached above.
    unsafe { (module.functions().thread_detach)() };
    body
}

fn write_script(dir: &std::path::Path, name: &str, source: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, source).expect("script");
    path.to_string_lossy().into_owned()
}

/// Serve one request **with a deadline**, which is what makes a restart's stale state visible.
///
/// The bug this guards: the shim's deadline table held a pointer into the *previous* engine's
/// executor globals, and only on macOS was it actually read — the monitor thread there, and not on
/// Linux — so a restart that left a slot armed wrote into freed memory and crashed in whichever
/// test happened to be running. Without a deadline armed, the stale pointer is never dereferenced
/// and the whole thing is invisible; that is exactly why an ordinary two-round restart passed.
fn serve_timed(module: &volucer_module::LoadedModule, dir: &std::path::Path, round: u32) -> String {
    // SAFETY: registering this thread before its first request, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    assert_eq!(
        rc,
        volucer_module::abi::OK,
        "vm_thread_attach refused round {round}"
    );

    // A bounded script with a generous deadline: the point is that a deadline is *armed* and then
    // outlives the engine, not that it fires.
    let script = write_script(
        dir,
        &format!("round{round}.php"),
        &format!("<?php echo 'round {round}';"),
    );
    let body = execute_with_timeout(module, &script, 60);
    assert_eq!(
        body.trim(),
        format!("round {round}"),
        "round {round} served the wrong body"
    );

    // Run a second request on the same thread with **no** deadline, so the arming and disarming
    // paths are both used within one engine's lifetime.
    let plain = write_script(
        dir,
        &format!("round{round}-plain.php"),
        &format!("<?php echo 'plain {round}';"),
    );
    assert_eq!(execute(module, &plain).trim(), format!("plain {round}"));

    // SAFETY: this thread attached above.
    unsafe { (module.functions().thread_detach)() };
    body
}

fn execute(module: &volucer_module::LoadedModule, script: &str) -> String {
    execute_with_timeout(module, script, 0)
}

/// `timeout_seconds` of 0 means "no deadline", matching the ABI's `timeout` field.
fn execute_with_timeout(
    module: &volucer_module::LoadedModule,
    script: &str,
    timeout_seconds: u64,
) -> String {
    let view = volucer_module::abi::RequestView::builder()
        .method("GET")
        .uri(script)
        .script(script)
        .server("REQUEST_METHOD", "GET")
        .server("SCRIPT_FILENAME", script)
        .timeout_seconds(timeout_seconds)
        .build()
        .expect("the request has no NUL");

    let mut raw = volucer_module::abi::AbiResponse::default();
    // SAFETY: `view` is alive for the call and `raw` is a valid, zeroed response.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    assert_eq!(rc, volucer_module::abi::OK, "vm_execute");
    // SAFETY: `execute` filled `raw`, and this is the only place it is freed.
    let response = unsafe { volucer_module::abi::ResponseView::take(module.functions(), &mut raw) };
    String::from_utf8_lossy(&response.body).into_owned()
}

/// The entry point every child is spawned into.
#[test]
fn the_child_runs_one_scenario() {
    if run_child().is_none() {
        // The parent's half is the cases below; this test only exists so a child can be spawned into
        // exactly one test by name.
    }
}

fn run(scenario: &str, module: &std::path::Path, env: &[(&str, String)]) -> std::process::Output {
    let mut command = Command::new(std::env::current_exe().expect("the test binary"));
    // One test by name, so the child does not run the whole file and start a second engine from a
    // second test. `extension_crash.rs` records what happens without this.
    command
        .args([
            "--exact",
            "the_child_runs_one_scenario",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_SCENARIO, scenario)
        .env(CHILD_MODULE, module)
        .env_remove("VOLUCER_REQUIRE_PHP");
    for (key, value) in env {
        command.env(key, value);
    }
    if let Some(value) = malloc_check_env() {
        command.env("MallocScribble", value);
        command.env("MallocErrorAbort", value);
    }
    let output = command.output().expect("the child runs");
    // Make the abort legible in the assertion. Darwin's allocator prints its reason to stderr and
    // aborts, so "signal 6" on its own says nothing about *why*.
    if !output.status.success() && cfg!(target_os = "macos") {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.contains("MallocScribble") {
            eprintln!(
                "note: the child {} while the allocator check was on; the abort's own message is \
                 in stderr and names the corrupted allocation",
                status_phrase(&output.status)
            );
        }
    }
    output
}

/// How the child ended, in one phrase.
fn status_phrase(status: &std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        format!("exited with code {code}")
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                return format!("was killed by signal {signal}");
            }
        }
        "ended with an unknown status".to_string()
    }
}

/// Turn the platform's allocator checking on for a child process, or `None` where there is none.
///
/// # Why this exists: a latent use-after-free that the ordinary run hides
///
/// On macOS the restart case below is a **use-after-free that usually survives**. A single round is
/// clean; the second `start()` reads memory the first engine's shutdown freed. Ordinary runs mostly
/// get away with it — the suite passed eight consecutive full runs — because a freed block that has
/// not been reused still holds its old contents. That is the worst possible state for a test to be
/// in: it fails roughly one run in three, so it reads as flakiness, and a retry "fixes" it.
///
/// `MallocScribble` makes the allocator overwrite freed memory with `0x55555555` and
/// `MallocErrorAbort` aborts on the first bad request, which turns "gets away with it" into a
/// deterministic failure naming the structure. Measured: with these two set, both the restart
/// scenario **and** the unmodified one abort every time with
/// `Possible integer overflow in memory allocation (1431655765 * 32 + 32)` — `0x55555555` is the
/// scribble pattern and 32 is `sizeof(Bucket)`, so a hash's `nTableSize` is being read from freed
/// memory. Without them the same child completes.
///
/// The cause is not yet identified, and it predates this repository's macOS work: the shim from the
/// previous commit reproduces it identically. Candidates already excluded by measurement are the
/// deadline monitor, the exit observer, and `SG(server_context)`. Until it is found, this flag makes
/// the defect visible on every run rather than one in three, on macOS only — where the check exists.
fn malloc_check_env() -> Option<&'static str> {
    // `cfg!(target_os = "macos")` rather than the allocator's name: the two variables are Darwin's,
    // and on Linux the equivalent is MALLOC_PERTURB_, which this deliberately does not claim to set
    // without having measured it.
    cfg!(target_os = "macos").then_some("1")
}

/// Start, serve, stop, and do it again — in one process.
#[test]
fn an_engine_can_be_started_stopped_and_started_again() {
    let Some(module) = volucer_php_ffi::module_artifact() else {
        let reason =
            "no module was built beside the test binary (build -p volucer-php-module with an SDK)";
        volucer_php_ffi::require_engine_or_skip(reason);
        return;
    };
    let output = run("restart", &module, &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stdout.contains("skipped:") {
        volucer_php_ffi::require_engine_or_skip("the child had no engine");
        return;
    }
    assert!(
        output.status.success(),
        "two lifecycles in one process must both complete; exited with {:?}\nstdout:\n{stdout}\n\
         stderr:\n{stderr}",
        output.status
    );
    // Both rounds, and the *second* is the one that matters: a first round alone would pass on a
    // module that cannot restart.
    assert!(
        stdout.contains("ROUND 1: round 1"),
        "the first round must serve:\n{stdout}"
    );
    assert!(
        stdout.contains("ROUND 2: round 2"),
        "the engine must serve again after a stop, which is what 'startable again' means:\n{stdout}"
    );
}

/// A process that dies of a fault must be followed by a healthy one.
///
/// This is the documented recovery model, and the only way to test it is to let a real process die and
/// then start another.
#[test]
fn a_new_process_is_healthy_after_one_died_of_a_fault() {
    let Some(module) = volucer_php_ffi::module_artifact() else {
        let reason =
            "no module was built beside the test binary (build -p volucer-php-module with an SDK)";
        volucer_php_ffi::require_engine_or_skip(reason);
        return;
    };
    let Some((ext_dir, ext_name)) = crash_fixture() else {
        return;
    };

    // Child one: must die, and by a signal rather than by returning.
    let crashed = run(
        "crash",
        &module,
        &[
            (CHILD_EXT_DIR, ext_dir.clone()),
            (CHILD_EXT_NAME, ext_name.clone()),
        ],
    );
    let crash_stdout = String::from_utf8_lossy(&crashed.stdout);
    if crash_stdout.contains("skipped:") {
        volucer_php_ffi::require_engine_or_skip("the child had no engine");
        return;
    }
    assert!(
        !crashed.status.success(),
        "the fault must kill the child; it exited {:?}\nstdout:\n{crash_stdout}",
        crashed.status
    );
    // Specifically a fault, not the child's own "the fault returned" exit code. A plain `!success()`
    // would accept that, and the case would then be proving the opposite of what it claims.
    assert_ne!(
        crashed.status.code(),
        Some(3),
        "the fault returned instead of killing the process, so the documented crash model has changed:\n\
         {crash_stdout}"
    );
    #[cfg(windows)]
    assert_eq!(
        crashed.status.code(),
        Some(0xc000_0005u32 as i32),
        "the child must die of an access violation, not something else:\n{crash_stdout}"
    );

    // Child two: a fresh process, which a supervisor would start. Nothing from the dead one may be
    // left in the way.
    let healthy = run("after_crash", &module, &[]);
    let stdout = String::from_utf8_lossy(&healthy.stdout);
    let stderr = String::from_utf8_lossy(&healthy.stderr);
    if stdout.contains("skipped:") {
        volucer_php_ffi::require_engine_or_skip("the child had no engine");
        return;
    }
    assert!(
        healthy.status.success(),
        "the process started after a crash must be healthy; exited with {:?}\nstdout:\n{stdout}\n\
         stderr:\n{stderr}",
        healthy.status
    );
    assert!(
        stdout.contains("HEALTHY: round 1"),
        "the recovery process must actually serve a request:\n{stdout}"
    );
}

/// The crash fixture's directory and the name PHP knows it by.
fn crash_fixture() -> Option<(String, String)> {
    if !volucer_php_ffi::LINKED {
        volucer_php_ffi::require_engine_or_skip("this build has no engine");
        return None;
    }
    let dir = option_env!("OUT_DIR").map(PathBuf::from)?;
    let Some(name) = option_env!("VOLUCER_PROBE_EXTENSION") else {
        volucer_php_ffi::require_engine_or_skip("the crash fixture was not built");
        return None;
    };
    if !dir.join(name).is_file() {
        volucer_php_ffi::require_engine_or_skip("the crash fixture is not on disk");
        return None;
    }
    Some((dir.display().to_string(), "volucer_probe".to_string()))
}
