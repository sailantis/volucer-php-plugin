//! The conformance suite: the **real** `volucer_php` module, driven through Volucer's own loader.
//!
//! # Why this is a workspace member and the loader is not a dependency of it
//!
//! Two halves of one contract are written in two repositories, and each has to be able to prove its own
//! half without the other's toolchain:
//!
//! - **Volucer** tests the loader (`crates/volucer-module`) against `volucer-module-fixture`, a `cdylib`
//!   it builds itself. No PHP SDK, so that job runs on every platform and cannot pass by accident.
//! - **This repository** tests the real module against that same loader, consumed by git tag.
//!
//! What only *this* suite can prove is everything a fixture cannot: that the ABI the loader expects is the
//! ABI the C header actually declares, that the structs line up with a real engine's answers, and that a
//! real PHP request crosses without a socket.
//!
//! # The tag is the point
//!
//! `volucer-module` is pinned to `v0.8.0` and not to a branch. A module may only use entry points that
//! some Volucer release implements, so the pin states exactly which release this module speaks the ABI of.
//! Moving it is a decision, not something a `cargo update` does.
//!
//! # Engine-less builds
//!
//! A stub module (built without a PHP SDK) is refused by the loader, which is the correct behaviour and is
//! asserted here rather than skipped: the refusal itself is part of the contract. The request cases skip
//! with a printed reason, never as a silent pass.

use std::path::PathBuf;
use std::time::Duration;

use volucer_module::abi::{self, RequestView, ResponseView};
use volucer_module::{load, LoadedModule, ModuleError};

/// The artifact names valid on the *current* platform, most likely first.
///
/// Only names this platform can load are listed. A workspace shared between Windows and WSL leaves both
/// `volucer_php.dll` and `libvolucer_php.so` in `target/debug`, and a list that offered the foreign name as
/// a fallback picked it and reported `LoadLibraryExW` error 193 — "not a valid Win32 application" — which
/// reads like a broken module rather than a stale file from the other platform. A host must not load
/// another platform's binary at all, so the list does not offer one.
#[cfg(windows)]
const MODULE_NAMES: &[&str] = &["volucer_php.dll"];
#[cfg(target_os = "macos")]
const MODULE_NAMES: &[&str] = &["libvolucer_php.dylib"];
#[cfg(all(unix, not(target_os = "macos")))]
const MODULE_NAMES: &[&str] = &["libvolucer_php.so"];

/// Find the module this workspace has built, beside the test binary.
fn module_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("VOLUCER_PHP_MODULE") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let mut dir = std::env::current_exe().ok()?;
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }
    MODULE_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// The module, or the reason it cannot be used.
///
/// # Why one shared, started module
///
/// The module allows one engine per process and requires `start`/`stop` on the same thread. libtest runs
/// each test on its own thread, so a per-test start would make that thread the engine's owner and then let
/// it exit — which is exactly the failure the module's own suite was rewritten to avoid, measured there as
/// four of nine cases failing with `vm_execute` returning `ERR_NOT_STARTED`.
///
/// So the engine is started once, on a dedicated owner thread that parks for the process's life, and every
/// test shares it.
fn started_module() -> Result<&'static LoadedModule, String> {
    static MODULE: std::sync::OnceLock<Result<LoadedModule, String>> = std::sync::OnceLock::new();
    static STARTED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

    let module = MODULE.get_or_init(|| {
        let Some(path) = module_path() else {
            return Err(
                "no module was built beside the test binary (build -p volucer-php-module with an SDK)"
                    .to_string(),
            );
        };
        load(&path).map_err(|err| match err {
            ModuleError::NoEngine { .. } => {
                format!("{} was built without a PHP engine", path.display())
            }
            other => format!("{}: {other}", path.display()),
        })
    });
    let module = module.as_ref().map_err(Clone::clone)?;

    let outcome = STARTED.get_or_init(|| {
        // **The ini is built here, before the one engine in this process starts**, and the extension case is
        // why: `extension_dir` is a `PHP_INI_SYSTEM` directive, so no script can set it afterwards. Measured:
        // `ini_set('extension_dir', …)` returns `false` and a `dl()` then fails with
        // `Temporary module name should contain only filename`, because the engine looked in the directory it
        // was started with.
        //
        // `VOLUCER_EXT_TEST` therefore configures the *engine* rather than only the script, which is also the
        // honest model of a deployment: the module is started with the ini the operator wrote, and the
        // conformance case then proves that an extension in that directory loads.
        let ini = std::env::var_os("VOLUCER_EXT_TEST")
            .map(std::path::PathBuf::from)
            .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
            .filter(|directory| directory.is_dir())
            .map(|directory| format!("extension_dir={}\n", directory.display()))
            .unwrap_or_default();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("php-engine-owner".to_string())
            .spawn(move || {
                let result = module.start(&ini, None).map_err(|err| err.to_string());
                let failed = result.is_err();
                let _ = ready_tx.send(result);
                if failed {
                    return;
                }
                loop {
                    std::thread::park();
                }
            })
            .map_err(|err| format!("could not start the engine owner thread: {err}"))?;

        match ready_rx.recv() {
            Ok(outcome) => outcome,
            Err(_) => Err("the engine owner thread died before reporting".to_string()),
        }
    });
    outcome.as_ref().map_err(Clone::clone)?;

    Ok(module)
}

/// Skip the calling test, printing why.
macro_rules! require_engine {
    ($name:literal) => {
        match started_module() {
            Ok(module) => module,
            Err(reason) => {
                volucer_php_ffi::require_engine_or_skip(&reason);
                eprintln!("skip {}: {reason}", $name);
                return;
            }
        }
    };
}

/// Attach the calling thread for the duration of a test.
///
/// A guard, because detaching is not optional: a thread that exits while still registered leaves the
/// engine holding a registration for memory that is about to be freed.
struct Attached<'a> {
    module: &'a LoadedModule,
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        // SAFETY: this thread attached, and detaches exactly once, here.
        unsafe { (self.module.functions().thread_detach)() };
    }
}

fn attach(module: &LoadedModule) -> Attached<'_> {
    // SAFETY: registering before the first request on this thread, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    assert_eq!(rc, abi::OK, "vm_thread_attach: {}", module.last_error());
    Attached { module }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-php-conformance-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run one request through the safe views.
fn run(
    module: &LoadedModule,
    script: &std::path::Path,
    method: &str,
    body: &[u8],
    content_type: Option<&str>,
) -> ResponseView {
    let script = script.to_string_lossy().into_owned();
    let mut builder = RequestView::builder()
        .method(method)
        .uri(&script)
        .body(body)
        .script(&script)
        .server("REQUEST_METHOD", method)
        .server("SCRIPT_FILENAME", &script)
        .server("SERVER_PROTOCOL", "HTTP/1.1");
    if let Some(content_type) = content_type {
        builder = builder.content_type(content_type);
    }
    let view = builder.build().expect("the request has no NUL");

    let mut raw = abi::AbiResponse::default();
    // SAFETY: `view` is alive for the whole call, and `raw` is a valid, zeroed response.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    assert_eq!(
        rc,
        abi::OK,
        "vm_execute failed ({rc}): {}",
        module.last_error()
    );
    // SAFETY: `execute` filled `raw`, and this is the only place it is freed.
    unsafe { ResponseView::take(module.functions(), &mut raw) }
}

// ---------------------------------------------------------------------------
// File-level cases: these run everywhere
// ---------------------------------------------------------------------------

#[test]
fn a_missing_module_names_the_path_it_could_not_open() {
    let err = load(std::path::Path::new("/nonexistent/libvolucer_php.so")).unwrap_err();
    assert!(matches!(err, ModuleError::Open { .. }), "{err:?}");
    assert!(
        err.to_string().contains("/nonexistent/libvolucer_php.so"),
        "the error must name the path, got {err}"
    );
}

#[test]
fn a_file_that_is_not_a_shared_object_is_refused_at_open() {
    let dir = scratch("not-a-library");
    let path = dir.join(MODULE_NAMES[0]);
    std::fs::write(&path, b"not an ELF or PE image").unwrap();

    let err = load(&path).unwrap_err();
    assert!(
        matches!(err, ModuleError::Open { .. }),
        "a malformed image must fail at open, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_module_built_without_an_engine_is_refused_with_a_reason_that_says_so() {
    // The refusal is part of the contract rather than an inconvenience: a stub module is a real, loadable
    // artifact, and an operator who has one must learn that the *build* has no interpreter instead of
    // watching every request fail as though their configuration were wrong.
    let Some(path) = module_path() else {
        eprintln!("skip a_module_built_without_an_engine_is_refused_with_a_reason_that_says_so: no module built");
        return;
    };
    match load(&path) {
        Ok(module) => eprintln!(
            "skip a_module_built_without_an_engine_is_refused_with_a_reason_that_says_so: {} has an engine ({})",
            path.display(),
            module.identity().version
        ),
        Err(ModuleError::NoEngine { message, .. }) => assert!(
            message.contains("without a"),
            "the refusal must explain itself, got {message}"
        ),
        Err(err) => panic!("expected a no-engine refusal, got {err:?}"),
    }
}

#[test]
fn the_modules_abi_is_the_one_the_loader_speaks() {
    // The assertion the whole split exists for: the C header the module was built against and the Rust
    // mirror in `volucer_module::abi` are separate declarations of one layout, and this is the only place
    // both are present at once.
    let module = require_engine!("the_modules_abi_is_the_one_the_loader_speaks");
    assert_eq!(module.identity().abi_version, abi::ABI_VERSION);
    assert_eq!(module.identity().language, "php");
    assert!(!module.identity().version.is_empty());
    assert!(module.identity().linked, "load refuses an unlinked module");
    assert!(
        module.identity().thread_safe,
        "load refuses a non-ZTS module, because a backend serves concurrent requests"
    );
    assert!(
        module.identity().module_api > 0,
        "the Zend module API must be reported so an extension can be checked against it"
    );
}

// ---------------------------------------------------------------------------
// Request cases: these need an engine
// ---------------------------------------------------------------------------

#[test]
fn a_request_runs_through_the_safe_views() {
    let module = require_engine!("a_request_runs_through_the_safe_views");
    let _attached = attach(module);

    let dir = scratch("request");
    let script = dir.join("index.php");
    std::fs::write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\nheader('X-Test: one');\n\
         http_response_code(202);\necho 'body';\n",
    )
    .unwrap();

    let response = run(module, &script, "GET", b"", None);
    assert_eq!(response.status, 202);
    assert_eq!(response.body, b"body");
    assert_eq!(response.header("x-test"), Some("one"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_request_body_crosses_without_a_copy_surviving_it() {
    let module = require_engine!("a_request_body_crosses_without_a_copy_surviving_it");
    let _attached = attach(module);

    let dir = scratch("body");
    let script = dir.join("body.php");
    std::fs::write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\n\
         echo strtoupper(file_get_contents('php://input'));\n",
    )
    .unwrap();

    let response = run(module, &script, "POST", b"a body", Some("text/plain"));
    assert_eq!(response.body, b"A BODY");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_server_entry_reaches_the_interpreter_intact() {
    // **The test the arena change needs.** The view now packs names and values into one buffer with a
    // terminator after each, because the ABI carries lengths but the interpreter reads C strings. A
    // packing mistake would truncate a value at a byte it should have kept, so this asserts every entry
    // arrives with its exact content — including one long enough to span any plausible inline buffer and
    // one whose value contains spaces and punctuation.
    let module = require_engine!("every_server_entry_reaches_the_interpreter_intact");
    let _attached = attach(module);

    let dir = scratch("server");
    let script = dir.join("server.php");
    std::fs::write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\n\
         foreach (['VOLUCER_A', 'VOLUCER_B', 'VOLUCER_C', 'VOLUCER_D'] as $name) {\n\
             echo $name, '=', $_SERVER[$name] ?? '<missing>', \"\\n\";\n\
         }\n",
    )
    .unwrap();

    let long = "x".repeat(300);
    let view = RequestView::builder()
        .method("GET")
        .uri("/server")
        .script(&script.to_string_lossy())
        .server("REQUEST_METHOD", "GET")
        .server("SCRIPT_FILENAME", &script.to_string_lossy())
        .server("VOLUCER_A", "short")
        .server(
            "VOLUCER_B",
            "with spaces and: punctuation, commas; and more",
        )
        .server("VOLUCER_C", &long)
        .server("VOLUCER_D", "")
        .build()
        .expect("the request has no NUL");

    let mut raw = abi::AbiResponse::default();
    // SAFETY: `view` is alive for the whole call, and `raw` is a valid, zeroed response.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    assert_eq!(rc, abi::OK, "vm_execute: {}", module.last_error());
    // SAFETY: `execute` filled `raw`, and this is the only place it is freed.
    let response = unsafe { ResponseView::take(module.functions(), &mut raw) };

    let body = String::from_utf8_lossy(&response.body);
    // Compared as **whole lines**, not by `contains`, and that distinction is the point: a length error
    // truncates a value while leaving the prefix that `contains` would happily find. Verified by
    // shortening every reported value length by one, which fails below with `"VOLUCER_A=shor"`.
    //
    // The terminators in the arena are **not** what this catches, and the test was checked for that too:
    // removing them entirely still passes, because every consumer here reads a name or value by the
    // length beside it and makes its own `CString` before PHP sees it. They are kept because that is the
    // contract a C reader expects, not because this suite depends on them.
    let lines: Vec<&str> = body.lines().collect();
    let expected = [
        "VOLUCER_A=short",
        "VOLUCER_B=with spaces and: punctuation, commas; and more",
    ];
    for (index, want) in expected.iter().enumerate() {
        assert_eq!(
            lines.get(index).copied(),
            Some(*want),
            "line {index} must be exactly {want:?}; a value one byte short means the length beside \
             it disagrees with the bytes in the arena. Body was {body:?}"
        );
    }
    assert_eq!(
        lines.get(2).copied(),
        Some(format!("VOLUCER_C={long}").as_str()),
        "a 300-byte value must arrive whole and alone on its line. Body was {} bytes",
        body.len()
    );
    assert_eq!(
        lines.get(3).copied(),
        Some("VOLUCER_D="),
        "an empty value must arrive as an empty string, not as absent and not merged into the \
         previous value. Body was {body:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn exit_is_an_outcome_rather_than_an_error() {
    let module = require_engine!("exit_is_an_outcome_rather_than_an_error");
    let _attached = attach(module);

    let dir = scratch("exit");
    let script = dir.join("exit.php");
    std::fs::write(
        &script,
        "<?php\nhttp_response_code(204);\necho 'bye';\nexit;\n",
    )
    .unwrap();

    let response = run(module, &script, "GET", b"", None);
    assert_eq!(
        response.outcome,
        abi::OUTCOME_EXIT,
        "exit() must be an outcome; the loader returned OK because a response exists"
    );
    assert_eq!(response.status, 204);
    assert_eq!(response.body, b"bye");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_start_is_refused_by_the_module() {
    let module = require_engine!("a_second_start_is_refused_by_the_module");
    let _attached = attach(module);

    // The loader does not paper over this: one engine per process is the module's rule, and a host that
    // tried twice must see the module's own answer rather than a silent second engine.
    let second = module.start("", None);
    assert!(second.is_err(), "a second start must fail, got {second:?}");
}

#[test]
fn a_custom_extension_loads_through_dl() {
    // Phase 0's exit criterion, and the reason it is in this repository rather than Volucer's: it needs a
    // real interpreter to load anything into. `VOLUCER_EXT_TEST` names a `.so`/`.dll` the suite should ask
    // the interpreter to `dl()`; without it the case skips.
    let module = require_engine!("a_custom_extension_loads_through_dl");
    let _attached = attach(module);

    let Some(extension) = std::env::var_os("VOLUCER_EXT_TEST") else {
        eprintln!("skip a_custom_extension_loads_through_dl: VOLUCER_EXT_TEST is not set");
        return;
    };
    let extension = std::path::PathBuf::from(extension);

    // **`dl()` takes a bare file name, not a path.** Measured: a full path is refused with
    // `dl(): Temporary module name should contain only filename`, so the directory has to arrive through
    // `extension_dir` — which is why [`started_module`] sets it from this variable before the engine
    // starts. What is left to prove here is the loading path.
    let file = extension
        .file_name()
        .expect("the variable names a file")
        .to_string_lossy()
        .into_owned();
    // `extension_dir` is a `PHP_INI_SYSTEM` directive, so it was set when the engine started — see
    // [`started_module`], which reads this same variable for exactly that reason. What is left to prove here
    // is the loading path: a bare file name resolves inside that directory, `dl()` accepts it, and the
    // extension's function becomes callable.
    //
    // `@dl()` because a *successful* load still leaves nothing in `error_get_last()` on some builds, while a
    // failure always does — so the assertion reads the outcome rather than the warning.
    let dir = scratch("extension");
    let script = dir.join("dl.php");
    std::fs::write(
        &script,
        format!(
            "<?php\nheader('Content-Type: text/plain');\n\
             if (!extension_loaded('dltest')) {{ @dl('{file}'); }}\n\
             echo function_exists('dltest_answer')\n\
                 ? dltest_answer()\n\
                 : ('missing: ' . (error_get_last()['message'] ?? 'the extension did not register'));\n",
        ),
    )
    .unwrap();

    let response = run(module, &script, "GET", b"", None);
    let body = String::from_utf8_lossy(&response.body);
    assert!(
        body.contains("extension reached the engine"),
        "the extension must load and its function must be callable, got {body:?}; module said: {}",
        response.log
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lanes_run_in_parallel_through_one_module() {
    let module = require_engine!("lanes_run_in_parallel_through_one_module");
    let _attached = attach(module);

    let dir = scratch("parallel");
    let script = dir.join("sleep.php");
    std::fs::write(
        &script,
        "<?php\nusleep(100000);\nheader('Content-Type: text/plain');\necho 'lane';\n",
    )
    .unwrap();

    let started = std::time::Instant::now();
    let bodies: Vec<Vec<u8>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let script = script.clone();
                scope.spawn(move || {
                    // Each lane registers itself, which is exactly the contract a backend has to honour: the
                    // loader cannot do it for them, because registration is per-thread.
                    let _lane = attach(module);
                    run(module, &script, "GET", b"", None).body
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("lane"))
            .collect()
    });
    let elapsed = started.elapsed();

    assert_eq!(bodies, vec![b"lane".to_vec(); 4]);
    // Four 100 ms requests on four lanes take roughly one sleep. The bound is loose because CI is slow; the
    // claim is about parallelism, not about a number.
    assert!(
        elapsed < Duration::from_millis(350),
        "four lanes took {elapsed:?}, so they did not run in parallel"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
