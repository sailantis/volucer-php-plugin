//! The module's C ABI, exercised through a real `dlopen`.
//!
//! These tests load the built shared object rather than calling Rust functions directly, because the
//! contract under test *is* the C ABI: struct layout, ownership, the error/outcome split, and the
//! thread rules. Calling the same functions in-process would compile against Rust's idea of the
//! signatures and prove nothing about the boundary a host actually crosses.
//!
//! # What runs without a PHP engine
//!
//! The module always builds — a build with no `PHP_SDK_PATH` produces a real shared object that
//! reports `linked = false`. Those cases run everywhere and assert the honest-failure behaviour:
//! every call that needs an engine returns `VM_ERR_NO_ENGINE` rather than pretending to work.
//!
//! # What needs an engine
//!
//! Everything that executes PHP skips, with a printed reason, when the loaded module reports no
//! engine. A skip is visible; it is not disguised as a pass.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_long};
use std::path::{Path, PathBuf};
use std::ptr;

use libloading::Library;

const VM_ABI_VERSION: c_int = 1;

const VM_OK: c_int = 0;
const VM_ERR_ALREADY_STARTED: c_int = -2;
const VM_ERR_BAD_ARGUMENT: c_int = -6;
const VM_ERR_NO_ENGINE: c_int = -8;

const VM_OUTCOME_OK: c_int = 0;
const VM_OUTCOME_EXIT: c_int = -2;

#[repr(C)]
#[derive(Default, Clone)]
struct VmPair {
    name: *const c_char,
    name_len: usize,
    value: *const c_char,
    value_len: usize,
}

#[repr(C)]
#[derive(Default)]
struct VmRequest {
    method: *const c_char,
    method_len: usize,
    uri: *const c_char,
    uri_len: usize,
    query: *const c_char,
    query_len: usize,
    content_type: *const c_char,
    content_type_len: usize,
    cookie: *const c_char,
    cookie_len: usize,
    body: *const c_char,
    body_len: usize,
    script: *const c_char,
    script_len: usize,
    server: *const VmPair,
    server_count: usize,
    timeout_seconds: c_long,
}

#[repr(C)]
struct VmHeader {
    name: *const c_char,
    name_len: usize,
    value: *const c_char,
    value_len: usize,
}

#[repr(C)]
#[derive(Default)]
struct VmResponse {
    outcome: c_int,
    status: c_int,
    body: *const c_char,
    body_len: usize,
    headers: *mut VmHeader,
    header_count: usize,
    log: *const c_char,
    log_len: usize,
    had_fatal: c_int,
    owner: *mut std::ffi::c_void,
}

#[repr(C)]
#[derive(Default)]
struct VmIdentity {
    abi_version: c_int,
    linked: c_int,
    thread_safe: c_int,
    module_api: c_int,
    language: *const c_char,
    language_len: usize,
    version: *const c_char,
    version_len: usize,
}

#[repr(C)]
struct VmConfig {
    config: *const c_char,
    config_len: usize,
    log: Option<extern "C" fn(*const c_char, usize)>,
}

type AbiVersion = unsafe extern "C" fn() -> c_int;
type Identity = unsafe extern "C" fn(*mut VmIdentity) -> c_int;
type Start = unsafe extern "C" fn(*const VmConfig) -> c_int;
type ThreadAttach = unsafe extern "C" fn() -> c_int;
type ThreadDetach = unsafe extern "C" fn();
type Execute = unsafe extern "C" fn(*const VmRequest, *mut VmResponse) -> c_int;
type ResponseFree = unsafe extern "C" fn(*mut VmResponse);
type LastError = unsafe extern "C" fn() -> *const c_char;

/// The loaded module.
///
/// One instance per test binary, because the module allows one engine per process and keeps
/// process-wide state. Tests share it through [`Module::shared`].
///
/// `vm_stop` is deliberately **not** resolved here. Stopping the engine would tear it down under every
/// other test in the binary, and a per-test process would make each test pay a full engine start. The
/// lifecycle is covered instead by `tests/stop.rs`, which runs start → request → detach → stop in a
/// subprocess so that an abort during shutdown is observable rather than fatal to this suite.
///
/// That used to point at the `direct_load` example, and the pointer was wrong in a way that mattered:
/// nothing in this repository called `vm_stop`, so when it corrupted the heap on Windows no test could
/// fail, and the example's crash on the way to shutdown was misread as a second-request bug.
struct Module {
    version: AbiVersion,
    identity: Identity,
    start: Start,
    thread_attach: ThreadAttach,
    thread_detach: ThreadDetach,
    execute: Execute,
    response_free: ResponseFree,
    last_error: LastError,
    _library: Library,
}

// SAFETY: the ABI documents `vm_execute` as callable from any attached thread, and these pointers
// point into a shared object that lives for the process. The engine tests below are what exercise
// that claim.
unsafe impl Send for Module {}
unsafe impl Sync for Module {}

/// Start the engine on a thread that stays alive for the whole process, and wait until it has.
///
/// # Why a dedicated owner thread
///
/// The ABI says `vm_start` and `vm_stop` must run on the *same* thread, and that every other thread
/// attaches and detaches around its own work. libtest runs each test on a fresh thread, so starting
/// the engine directly in a test would mean the starting thread dies when that test ends — and PHP's
/// TSRM would be left holding a registration for a thread that no longer exists.
///
/// Measured, before this existed: the first engine test passed and every later one saw a TSRM
/// failure or a stale error, because `ts_resource()` was being asked to register a new thread while
/// TSRM still listed a dead one. A host has the same constraint for the same reason, so the harness
/// models it rather than papering over it.
fn start_owner_thread(module: &'static Module) {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    // The thread parks forever: it is the engine's owner, and stopping it is the process's end.
    std::thread::Builder::new()
        .name("php-engine-owner".to_string())
        .spawn(move || {
            // SAFETY: the first start in this process.
            let outcome = unsafe { (module.start)(ptr::null()) };
            let result = if outcome == VM_OK {
                Ok(())
            } else {
                Err(format!("vm_start returned {outcome}: {}", module.error()))
            };
            let failed = result.is_err();
            let _ = ready_tx.send(result);
            if failed {
                return;
            }
            // Park so this thread — and its TSRM registration — outlives every test.
            loop {
                std::thread::park();
            }
        })
        .expect("spawn the engine owner thread");

    match ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(message)) => panic!("the engine did not start: {message}"),
        Err(_) => panic!("the engine owner thread died before reporting"),
    }
}

impl Module {
    fn shared() -> &'static Module {
        static MODULE: std::sync::OnceLock<Module> = std::sync::OnceLock::new();
        MODULE.get_or_init(|| {
            // SAFETY: `load` checks the ABI version before returning.
            unsafe { Module::load(&module_path()) }.expect("the module must load")
        })
    }

    unsafe fn load(path: &Path) -> Result<Module, String> {
        let library = unsafe { load_globally(path) }?;

        macro_rules! resolve {
            ($name:literal, $ty:ty) => {
                *library
                    .get::<$ty>(concat!($name, "\0").as_bytes())
                    .map_err(|e| format!("{}: {e}", $name))?
            };
        }

        let module = unsafe {
            Module {
                version: resolve!("vm_abi_version", AbiVersion),
                identity: resolve!("vm_identity", Identity),
                start: resolve!("vm_start", Start),
                thread_attach: resolve!("vm_thread_attach", ThreadAttach),
                thread_detach: resolve!("vm_thread_detach", ThreadDetach),
                execute: resolve!("vm_execute", Execute),
                response_free: resolve!("vm_response_free", ResponseFree),
                last_error: resolve!("vm_last_error", LastError),
                _library: library,
            }
        };

        let abi = unsafe { (module.version)() };
        if abi != VM_ABI_VERSION {
            return Err(format!(
                "the module speaks ABI {abi}, these tests speak {VM_ABI_VERSION}"
            ));
        }
        Ok(module)
    }

    fn error(&self) -> String {
        // SAFETY: documented as never NULL and valid until the next failing call on this thread.
        unsafe { CStr::from_ptr((self.last_error)()) }
            .to_string_lossy()
            .into_owned()
    }

    /// Whether the module has a PHP engine. Everything that runs PHP needs this.
    fn has_engine(&self) -> bool {
        let mut identity = VmIdentity::default();
        // SAFETY: `identity` is a valid, writable struct.
        let rc = unsafe { (self.identity)(&mut identity) };
        rc == VM_OK && identity.linked != 0
    }

    /// Make sure the engine is running, starting it on the owner thread if this is the first caller.
    fn ensure_started(&self) -> &'static Module {
        static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        STARTED.get_or_init(|| {
            // SAFETY: `shared` returns a `&'static Module`, which is what the owner thread needs.
            let module: &'static Module = Module::shared();
            start_owner_thread(module);
        });
        Module::shared()
    }

    /// Attach the calling thread and return a guard that detaches it on drop.
    ///
    /// The guard exists because detaching is not optional: a thread that exits while registered
    /// leaves TSRM pointing at memory that is about to be freed, which is the failure this harness
    /// was rewritten to avoid.
    fn attach(&self) -> Attached<'_> {
        // SAFETY: attaching before any request, as the ABI requires.
        let rc = unsafe { (self.thread_attach)() };
        assert_eq!(rc, VM_OK, "vm_thread_attach: {}", self.error());
        Attached { module: self }
    }
}

/// A thread attached to the engine, detached when this drops.
struct Attached<'a> {
    module: &'a Module,
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        // SAFETY: this thread attached, and detaches exactly once, here.
        unsafe { (self.module.thread_detach)() };
    }
}

#[cfg(unix)]
unsafe fn load_globally(path: &Path) -> Result<Library, String> {
    use libloading::os::unix::{Library as OsLibrary, RTLD_GLOBAL, RTLD_NOW};

    // `RTLD_GLOBAL`, not libloading's `RTLD_LOCAL` default. A PHP extension resolves Zend symbols
    // from the process, so the tests load the module the way a host must.
    //
    // `open` takes `Option<&Path>` because the Unix constructor also accepts a pre-loaded handle; a
    // path is the only shape used here.
    let library = unsafe { OsLibrary::open(Some(path), RTLD_NOW | RTLD_GLOBAL) }
        .map_err(|e| format!("dlopen {}: {e}", path.display()))?;
    Ok(library.into())
}

#[cfg(windows)]
unsafe fn load_globally(path: &Path) -> Result<Library, String> {
    unsafe { Library::new(path) }.map_err(|e| format!("LoadLibrary({}): {e}", path.display()))
}

/// The artifact names valid on the *current* platform.
///
/// Only names this platform can load are listed, and that is a fix rather than tidiness. A workspace shared
/// between Windows and WSL leaves both `libvolucer_php.so` and `volucer_php.dll` in `target/debug`, so a list
/// offering all three names picked the foreign one and reported `LoadLibraryExW failed` — which reads like a
/// broken module rather than a stale file from the other platform. Measured: fourteen of fourteen cases failed
/// that way after a WSL build wrote its `.so` into the shared target directory. A test must not load another
/// platform's binary at all.
#[cfg(windows)]
const MODULE_NAMES: &[&str] = &["volucer_php.dll"];
#[cfg(target_os = "macos")]
const MODULE_NAMES: &[&str] = &["libvolucer_php.dylib"];
#[cfg(all(unix, not(target_os = "macos")))]
const MODULE_NAMES: &[&str] = &["libvolucer_php.so"];

/// The built module, beside the test binary.
///
/// The search, and the `cargo build` that makes the artifact exist when it does not, live in
/// `volucer_php_ffi::module_artifact`; this is only the "must have one" wrapper. `cargo test` does
/// not build a `cdylib`, so without that build this suite panicked on every clean machine — which is
/// what CI did on every push.
fn module_path() -> PathBuf {
    volucer_php_ffi::module_artifact().unwrap_or_else(|| {
        panic!(
            "no {} found beside the test binary and building it did not produce one; set \
             VOLUCER_PHP_MODULE to the built shared object",
            MODULE_NAMES.join(" or ")
        )
    })
}

/// Read a `(ptr, len)` string the module owns.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes, or NULL with a zero length.
unsafe fn text<'a>(ptr: *const c_char, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).unwrap_or("<not utf-8>")
}

/// A scratch directory, unique per test.
fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-php-module-{test}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Skip with a printed reason when the module has no engine.
///
/// A macro rather than a helper because each caller has to `return` from its own scope rather than
/// from the helper.
macro_rules! require_engine {
    ($module:expr, $test:literal) => {
        if !$module.has_engine() {
            volucer_php_ffi::require_engine_or_skip(
                "this module was built without a PHP engine (set PHP_SDK_PATH to a shared SDK)",
            );
            eprintln!(
                "skip {}: this module was built without a PHP engine (set PHP_SDK_PATH to a shared SDK)",
                $test
            );
            return;
        }
    };
}

// ---------------------------------------------------------------------------
// Tests that run with or without an engine
// ---------------------------------------------------------------------------

/// The header is a C header, so a C compiler has to accept it.
///
/// This is not ceremony. `vm_identity` used to be both a struct typedef and a function, which compiles
/// as C++ and is an error in C — a struct tag, a typedef name and a function name share one namespace
/// there. The header advertised `extern "C"` and could not actually be included from C, so the only
/// consumer that could have used it was the one nobody wrote. Found by writing the host benchmark.
#[test]
fn the_header_compiles_as_c() {
    let header = Path::new(env!("CARGO_MANIFEST_DIR")).join("shim/volucer_php_module.h");
    let dir = scratch("header-c");
    let source = dir.join("include.c");
    std::fs::write(
        &source,
        format!(
            "#include \"{}\"\nint main(void) {{ vm_identity_info identity; (void)identity; return 0; }}\n",
            header.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();

    // `-fsyntax-only` rather than linking: the question is whether the declarations parse, not whether
    // a stub library exists.
    let out = std::process::Command::new("cc")
        .arg("-fsyntax-only")
        .arg("-Wall")
        .arg("-Werror")
        .arg(&source)
        .output();

    let Ok(out) = out else {
        eprintln!("skip the_header_compiles_as_c: no C compiler on this host");
        return;
    };
    assert!(
        out.status.success(),
        "the ABI header does not compile as C:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_module_reports_the_abi_it_implements() {
    let module = Module::shared();
    // SAFETY: no arguments, and the load already answered this once.
    assert_eq!(unsafe { (module.version)() }, VM_ABI_VERSION);
}

#[test]
fn identity_describes_the_language_and_the_engine_state() {
    let module = Module::shared();
    let mut identity = VmIdentity::default();
    // SAFETY: `identity` is valid and writable.
    let rc = unsafe { (module.identity)(&mut identity) };
    assert_eq!(rc, VM_OK, "{}", module.error());

    assert_eq!(identity.abi_version, VM_ABI_VERSION);
    // SAFETY: the module owns these buffers for the process's life.
    assert_eq!(
        unsafe { text(identity.language, identity.language_len) },
        "php"
    );
    assert_eq!(
        identity.language_len, 3,
        "the language must be the three bytes of `php`, not a NUL-terminated string"
    );
    assert_eq!(
        unsafe { text(identity.version, identity.version_len) }.len(),
        identity.version_len,
        "the version must be a length, not a strlen"
    );
}

#[test]
fn a_null_identity_pointer_is_refused_rather_than_dereferenced() {
    let module = Module::shared();
    // SAFETY: the module documents NULL as an error rather than a crash, which is the claim under
    // test. A module that dereferenced it would abort this test binary here.
    assert_eq!(
        unsafe { (module.identity)(ptr::null_mut()) },
        VM_ERR_BAD_ARGUMENT
    );
}

#[test]
fn a_null_response_pointer_is_refused() {
    let module = Module::shared();
    let request = VmRequest::default();
    // SAFETY: as above; NULL is documented as refused.
    assert_eq!(
        unsafe { (module.execute)(&request, ptr::null_mut()) },
        VM_ERR_BAD_ARGUMENT
    );
}

#[test]
fn a_null_request_is_refused() {
    let module = Module::shared();
    let mut response = VmResponse::default();
    // SAFETY: as above.
    assert_eq!(
        unsafe { (module.execute)(ptr::null(), &mut response) },
        VM_ERR_BAD_ARGUMENT
    );
}

#[test]
fn freeing_a_zeroed_response_is_harmless() {
    let module = Module::shared();
    let mut response = VmResponse::default();
    // SAFETY: a zeroed response has no owner, which the ABI documents as a no-op — twice, because a
    // host that frees on both an error path and a success path must not corrupt anything.
    unsafe {
        (module.response_free)(&mut response);
        (module.response_free)(&mut response);
    }
    assert!(response.owner.is_null());
}

#[test]
fn a_request_with_no_script_is_refused() {
    let module = Module::shared();
    let request = VmRequest::default();
    let mut response = VmResponse::default();
    // A request with no engine is refused before validation, and one with an engine is refused by
    // validation. Either answer is an explicit refusal rather than a run of whatever PHP defaults to.
    // SAFETY: both pointers are valid.
    let rc = unsafe { (module.execute)(&request, &mut response) };
    assert!(
        rc == VM_ERR_NO_ENGINE || rc == VM_ERR_BAD_ARGUMENT || rc == -1,
        "a request with no script must be refused, got {rc}"
    );
    // SAFETY: the call never filled the response, but the ABI makes freeing it safe regardless.
    unsafe { (module.response_free)(&mut response) };
}

#[test]
fn a_stub_module_refuses_every_engine_call() {
    let module = Module::shared();
    if module.has_engine() {
        eprintln!("skip a_stub_module_refuses_every_engine_call: this module has an engine");
        return;
    }

    // The honest-failure contract: every call that needs an engine names the reason rather than
    // returning a plausible zero.
    // SAFETY: the calls are documented to refuse in this state.
    unsafe {
        assert_eq!((module.start)(ptr::null()), VM_ERR_NO_ENGINE);
        assert_eq!((module.thread_attach)(), VM_ERR_NO_ENGINE);
        let request = VmRequest::default();
        let mut response = VmResponse::default();
        assert_eq!((module.execute)(&request, &mut response), VM_ERR_NO_ENGINE);
    }
    assert!(
        module.error().contains("no PHP engine"),
        "the error must explain itself, got {:?}",
        module.error()
    );
}

// ---------------------------------------------------------------------------
// Tests that need an engine
// ---------------------------------------------------------------------------

#[test]
fn a_started_engine_refuses_a_second_start() {
    let module = Module::shared();
    require_engine!(module, "a_started_engine_refuses_a_second_start");

    let module = module.ensure_started();
    // SAFETY: a second start must be refused rather than attempted. One engine per process.
    let second = unsafe { (module.start)(ptr::null()) };
    assert_eq!(
        second,
        VM_ERR_ALREADY_STARTED,
        "a second engine in one process must be refused, got {second}: {}",
        module.error()
    );
}

#[test]
fn a_request_runs_and_returns_status_headers_and_body() {
    let module = Module::shared();
    require_engine!(module, "a_request_runs_and_returns_status_headers_and_body");

    let module = module.ensure_started();
    let _attached = module.attach();

    let dir = scratch("request");
    let script = dir.join("index.php");
    std::fs::write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\nheader('X-Test: one');\n\
         http_response_code(202);\necho 'body';\n",
    )
    .unwrap();

    let answer = run(module, &script, "GET", "", None).expect("the request must run");
    println!(
        "status={} body={:?} headers={:?}",
        answer.status, answer.body, answer.headers
    );

    assert_eq!(answer.status, 202);
    assert_eq!(answer.body, "body");
    assert!(
        answer
            .headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("x-test") && value == "one"),
        "a response header must survive the boundary: {:?}",
        answer.headers
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn exit_is_a_response_rather_than_a_failure() {
    let module = Module::shared();
    require_engine!(module, "exit_is_a_response_rather_than_a_failure");

    let module = module.ensure_started();
    let _attached = module.attach();

    let dir = scratch("exit");
    let script = dir.join("exit.php");
    std::fs::write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\nhttp_response_code(204);\necho 'bye';\nexit;\n",
    )
    .unwrap();

    let answer = run_raw(module, &script, "GET", "", None).expect("the request must run");
    // The split the ABI exists to express: `exit()` produced a real answer, so `vm_execute` returned
    // VM_OK, and the *outcome* is what says the script stopped early.
    assert_eq!(
        answer.outcome, VM_OUTCOME_EXIT,
        "exit() must be reported as an outcome, not as a transport failure"
    );
    assert_eq!(answer.status, 204, "the status the script set must survive");
    assert_eq!(answer.body, "bye");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_fatal_error_is_reported_as_a_500_rather_than_a_200() {
    let module = Module::shared();
    require_engine!(
        module,
        "a_fatal_error_is_reported_as_a_500_rather_than_a_200"
    );

    let module = module.ensure_started();
    let _attached = module.attach();

    let dir = scratch("fatal");
    let script = dir.join("fatal.php");
    // An uncaught error is reported by PHP with `E_DONT_BAIL`, so the engine returns *normally* and
    // only `PG(last_error_type)` reveals it. Without that check this comes back 200 OK — which is
    // why the assertion is about the status and `had_fatal` rather than about the outcome. The
    // bailout path itself is covered by the FFI crate's own suite, where a real `zend_bailout` (a
    // memory limit rather than an uncaught throwable) is observable.
    std::fs::write(
        &script,
        "<?php\necho 'before';\nthis_function_does_not_exist();\n",
    )
    .unwrap();

    let answer = run_raw(module, &script, "GET", "", None).expect("the request must run");
    assert_eq!(answer.status, 500, "an uncaught error must not be a 200");
    assert_ne!(answer.had_fatal, 0, "PHP recorded a fatal error");
    assert!(
        answer.body.starts_with("before"),
        "the body must begin with what the script printed, got {:?}",
        answer.body
    );
    // PHP renders the fatal into the body when `display_errors` is on, which is what a SAPI sees. The
    // claim here is that the error page is delivered rather than swallowed — not that the body is
    // only the script's own output.
    assert!(
        answer.body.contains("undefined function"),
        "the fatal's own message must reach the body, got {:?}",
        answer.body
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_request_body_reaches_php_input() {
    let module = Module::shared();
    require_engine!(module, "a_request_body_reaches_php_input");

    let module = module.ensure_started();
    let _attached = module.attach();

    let dir = scratch("body");
    let script = dir.join("body.php");
    std::fs::write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\n\
         echo strtoupper(file_get_contents('php://input'));\n",
    )
    .unwrap();

    let answer =
        run(module, &script, "POST", "a body", Some("text/plain")).expect("the request must run");
    assert_eq!(answer.body, "A BODY");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_threads_serve_requests_in_parallel() {
    let module = Module::shared();
    require_engine!(module, "concurrent_threads_serve_requests_in_parallel");

    let module = module.ensure_started();

    let dir = scratch("parallel");
    let script = dir.join("sleep.php");
    // A short sleep makes overlap observable: four lanes that serialised would take four times as
    // long as one, and the assertion below is about the total rather than about any single request.
    std::fs::write(
        &script,
        "<?php\nusleep(100000);\nheader('Content-Type: text/plain');\necho getmypid();\n",
    )
    .unwrap();

    let started = std::time::Instant::now();
    let answers: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let script = script.clone();
                scope.spawn(move || {
                    // The guard attaches this lane before its first request and detaches it when the
                    // lane ends, which is exactly the ABI's contract for a host thread.
                    let _attached = module.attach();
                    run(module, &script, "GET", "", None)
                        .expect("lane request")
                        .body
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("lane thread"))
            .collect()
    });
    let elapsed = started.elapsed();

    assert_eq!(answers.len(), 4);
    assert!(
        answers.iter().all(|body| !body.is_empty()),
        "every lane must have served a request: {answers:?}"
    );
    // Four 100 ms requests on four lanes finish in roughly one sleep, not four. The bound is loose
    // because CI is slow and the claim is about parallelism, not about a number.
    assert!(
        elapsed < std::time::Duration::from_millis(350),
        "four lanes took {elapsed:?}, which means they did not run in parallel"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// What a test reads out of a response before freeing it.
struct Answer {
    outcome: c_int,
    status: c_int,
    body: String,
    headers: Vec<(String, String)>,
    had_fatal: c_int,
}

/// Run a request and require a completed script, returning the copied answer.
fn run(
    module: &Module,
    script: &Path,
    method: &str,
    body: &str,
    content_type: Option<&str>,
) -> Result<Answer, String> {
    let answer = run_raw(module, script, method, body, content_type)?;
    if answer.outcome != VM_OUTCOME_OK {
        return Err(format!(
            "the request did not complete: outcome {}, status {}",
            answer.outcome, answer.status
        ));
    }
    Ok(answer)
}

/// Run a request and copy the answer out, whether or not the script completed.
fn run_raw(
    module: &Module,
    script: &Path,
    method: &str,
    body: &str,
    content_type: Option<&str>,
) -> Result<Answer, String> {
    let script_owned = script.to_string_lossy().into_owned();
    let script_c = CString::new(script_owned.clone()).map_err(|_| "script has a NUL")?;
    let method_c = CString::new(method).map_err(|_| "method has a NUL")?;
    let body_c = CString::new(body).map_err(|_| "body has a NUL")?;
    let content_type_c = content_type
        .map(CString::new)
        .transpose()
        .map_err(|_| "content type has a NUL")?;

    let pairs: Vec<(CString, CString)> = [
        ("REQUEST_METHOD", method),
        ("SCRIPT_FILENAME", script_owned.as_str()),
        ("SERVER_PROTOCOL", "HTTP/1.1"),
    ]
    .iter()
    .map(|(name, value)| (CString::new(*name).unwrap(), CString::new(*value).unwrap()))
    .collect();
    let pair_structs: Vec<VmPair> = pairs
        .iter()
        .map(|(name, value)| VmPair {
            name: name.as_ptr(),
            name_len: name.as_bytes().len(),
            value: value.as_ptr(),
            value_len: value.as_bytes().len(),
        })
        .collect();

    let request = VmRequest {
        method: method_c.as_ptr(),
        method_len: method_c.as_bytes().len(),
        uri: script_c.as_ptr(),
        uri_len: script_c.as_bytes().len(),
        query: ptr::null(),
        query_len: 0,
        content_type: content_type_c
            .as_ref()
            .map_or(ptr::null(), |value| value.as_ptr()),
        content_type_len: content_type_c
            .as_ref()
            .map_or(0, |value| value.as_bytes().len()),
        cookie: ptr::null(),
        cookie_len: 0,
        body: body_c.as_ptr(),
        body_len: body_c.as_bytes().len(),
        script: script_c.as_ptr(),
        script_len: script_c.as_bytes().len(),
        server: pair_structs.as_ptr(),
        server_count: pair_structs.len(),
        timeout_seconds: 0,
    };

    let mut response = VmResponse::default();
    // SAFETY: `request` and `response` are valid for the call.
    let rc = unsafe { (module.execute)(&request, &mut response) };
    if rc != VM_OK {
        return Err(format!("vm_execute failed ({rc}): {}", module.error()));
    }

    // Copied before the free: every pointer belongs to the module until `vm_response_free`.
    let answer = Answer {
        outcome: response.outcome,
        status: response.status,
        body: unsafe { text(response.body, response.body_len) }.to_string(),
        headers: {
            let mut headers = Vec::with_capacity(response.header_count);
            for index in 0..response.header_count {
                // SAFETY: the array holds `header_count` entries, which the module filled. The
                // strings are owned by the response and live until the free below.
                headers.push(unsafe {
                    let header = &*response.headers.add(index);
                    (
                        text(header.name, header.name_len).to_string(),
                        text(header.value, header.value_len).to_string(),
                    )
                });
            }
            headers
        },
        had_fatal: response.had_fatal,
    };
    // SAFETY: `response` was filled by `vm_execute` and has not been freed.
    unsafe { (module.response_free)(&mut response) };
    Ok(answer)
}
