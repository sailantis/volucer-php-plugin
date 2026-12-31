//! A PHP engine in this process, behind one narrow C shim.
//!
//! # The two rules this API exists to enforce
//!
//! **One engine per process.** The engine owns process-global state: the module registry, the SAPI
//! struct, signal handlers, the Zend allocator. Two engines in one address space would share all of
//! it, so a second [`Engine::start`] returns an error rather than producing two runtimes that
//! corrupt each other. Different PHP versions run in different processes; that is the plugin model,
//! and this crate is the inside of one of those processes.
//!
//! **One PHP call per Rust frame.** PHP reports errors by `longjmp`ing through a jump buffer kept in
//! the engine's executor globals. That jump must not cross a Rust frame, so the C shim makes every
//! individual PHP call and returns an integer. This module turns those integers into an [`Outcome`]
//! and copies the response out before the request is torn down.
//!
//! # Threading
//!
//! The engine starts on one thread and that thread must stay registered until the engine is stopped.
//! Worker threads each call [`Handle::attach`]. Under ZTS every attached thread has its own executor,
//! compiler and SAPI globals, so requests on different threads are genuinely isolated.
//!
//! [`Engine::handle`] is the way to reach the engine from another thread: attaching is per-thread
//! state, not engine state, so the handle is `Send + Sync` while the engine itself is not tied to
//! the thread that happens to hold it.
//!
//! # Without a PHP SDK
//!
//! Everything here compiles and the types are usable with no PHP installed; the operations return
//! [`Error::NoEngine`]. `build.rs` decides, from `PHP_SDK_PATH`, whether the shim is linked.

use std::ffi::CString;
use std::fmt;
use std::marker::PhantomData;
use std::os::raw::{c_char, c_int, c_long, c_void};
use std::path::Path;
use std::ptr;
use std::sync::{Mutex, OnceLock};

/// The isolated host: serve PHP over the language protocol, in a process of its own.
///
/// Feature-gated because it is the *fallback* path, and a direct-module deployment has no reason to
/// compile a TCP listener. The whole module is behind the gate rather than only its body: it names
/// `volucer-language-protocol`, which is an optional dependency, so compiling it without the feature
/// is the one combination that cannot work.
#[cfg(feature = "host")]
pub mod host;
#[cfg(all(unix, feature = "serve"))]
pub mod serve;

/// Whether the C shim and a PHP engine are linked into this build.
pub const LINKED: bool = cfg!(php_linked);

/// Refuse to skip this test silently when the environment says the engine must be present.
///
/// The suites in this workspace skip instead of failing when there is no engine: a contributor with
/// no PHP should get a green run, and an `#[ignore]`d test would be invisible while a skip says why.
/// That is the right default. It also means an entire suite can report `ok` while executing nothing,
/// and the difference between "all 15 passed" and "all 15 returned early" is invisible in the output.
///
/// This was not hypothetical. CI carried the comment *"No job here links PHP"*, so every engine suite
/// skipped on every push, and a heap-corrupting startup bug lived in the shim with a green build the
/// whole time.
///
/// So a job that means to exercise the engine sets `VOLUCER_REQUIRE_PHP=1`, and any skip in that job
/// fails instead. Call this from the skip path, immediately before returning:
///
/// ```ignore
/// if !LINKED {
///     volucer_php_ffi::require_engine_or_skip("this build has no PHP engine");
///     return;
/// }
/// ```
///
/// It only *reads* the environment, so an ordinary run is unaffected.
///
/// # Panics
///
/// When `VOLUCER_REQUIRE_PHP` is set to anything but `0`, `false` or the empty string.
pub fn require_engine_or_skip(reason: &str) {
    let required = std::env::var("VOLUCER_REQUIRE_PHP")
        .map(|value| !matches!(value.trim(), "" | "0" | "false"))
        .unwrap_or(false);
    assert!(
        !required,
        "VOLUCER_REQUIRE_PHP is set, so this test must exercise a real PHP engine rather than skip: \
         {reason}"
    );
}

/// The built loadable module, beside the current test binary — building it if necessary.
///
/// Every suite that `dlopen`s the module needs this, and each one had its own copy of the search,
/// which is how they drifted: `abi.rs` panicked when the artifact was missing while the others
/// treated it as "nothing to do". Both behaviours were wrong for CI, because **`cargo test` does not
/// build a `cdylib`** — so on a clean machine the artifact the suites load does not exist, and the
/// suite under test is the very crate that was never built. CI ran red on every push because of it.
///
/// Order: `VOLUCER_PHP_MODULE` if set, then beside the test binary, then a `cargo build` of the
/// module (skipped when `VOLUCER_NO_BUILD` is set, for a job that builds the artifact itself and
/// wants to control the profile and the SDK). Returns `None` only when the artifact still is not
/// there, so a caller can decide whether that is a skip or a failure.
#[must_use]
pub fn module_artifact() -> Option<std::path::PathBuf> {
    const NAMES: &[&str] = &[
        #[cfg(windows)]
        "volucer_php.dll",
        #[cfg(target_os = "macos")]
        "libvolucer_php.dylib",
        #[cfg(all(unix, not(target_os = "macos")))]
        "libvolucer_php.so",
    ];

    if let Some(path) = std::env::var_os("VOLUCER_PHP_MODULE") {
        let path = std::path::PathBuf::from(path);
        return path.is_file().then_some(path);
    }

    let mut dir = std::env::current_exe().ok()?;
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }

    let find = |dir: &std::path::Path| {
        NAMES
            .iter()
            .map(|name| dir.join(name))
            .find(|candidate| candidate.is_file())
    };

    if let Some(found) = find(&dir) {
        return Some(found);
    }

    let refused = std::env::var("VOLUCER_NO_BUILD")
        .map(|value| !matches!(value.trim(), "" | "0" | "false"))
        .unwrap_or(false);
    if refused {
        return None;
    }

    // The profile has to match, because the loader compares what it finds against what it expects and
    // both halves must be built against the same SDK.
    let profile = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("debug");
    let mut command = std::process::Command::new(env!("CARGO"));
    command.args(["build", "-p", "volucer-php-module", "--lib"]);
    if profile == "release" {
        command.arg("--release");
    }
    if let Some(target) = dir.parent() {
        command.env("CARGO_TARGET_DIR", target);
    }
    // A failure here is not fatal: the caller reports "no artifact" and decides. The build's own
    // error is on stderr already, which is more useful than anything this could add.
    let _ = command.status();
    find(&dir)
}

/// Whether `VOLUCER_REQUIRE_PHP` demands a real engine in this run.
#[must_use]
pub fn engine_is_required() -> bool {
    std::env::var("VOLUCER_REQUIRE_PHP")
        .map(|value| !matches!(value.trim(), "" | "0" | "false"))
        .unwrap_or(false)
}

/// What a request did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The script ran to completion. The response is complete.
    Ok,
    /// The script called `exit()`/`die()`. The response is complete and keeps whatever status the
    /// script set. This is not an error.
    Exit,
    /// A bailout unwound the script: out of memory, a resource limit, OPcache, or an extension
    /// calling `zend_bailout()`. The body is truncated and the status is 500.
    Bailout,
    /// The request's deadline fired. The status is 500, but the body is a legitimate error page
    /// rather than a truncated one.
    ///
    /// The deadline comes from [`Request::timeout`], not from `max_execution_time` in a `php.ini` —
    /// see that field for why a shared directive cannot express it. The fatal PHP reports is
    /// nonetheless the ordinary `Maximum execution time of N seconds exceeded`: on a
    /// per-thread-timer build (ZTS on Linux/FreeBSD, or NTS) the shim arms PHP's own timer, and on
    /// the macOS/Windows ZTS build it raises PHP's own interrupt — either way PHP itself reports
    /// the timeout, rather than the shim unwinding the script from outside.
    Timeout,
    /// The streamed request body failed (too large, timed out, or a read error) before the script
    /// could use it. The status is 413, 408 or 502 and the body is a short explanation.
    BodyError,
}

impl Outcome {
    /// Whether the captured body can be delivered as-is.
    #[must_use]
    pub fn body_is_trustworthy(self) -> bool {
        matches!(
            self,
            Outcome::Ok | Outcome::Exit | Outcome::Timeout | Outcome::BodyError
        )
    }
}

/// Why an operation could not be performed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// This build has no PHP engine linked (`PHP_SDK_PATH` was unset at build time).
    #[error(
        "this build of volucer-php-ffi has no PHP engine linked (set PHP_SDK_PATH and rebuild)"
    )]
    NoEngine,

    /// An engine is already running in this process.
    #[error("a PHP engine is already running in this process; one engine per process")]
    AlreadyStarted,

    /// The engine refused to start.
    #[error("PHP engine startup failed: {0}")]
    Startup(String),

    /// An extension the host declared with `extension=` did not load.
    ///
    /// `missing` is the set of names `module_registry` does not contain, and `log` is PHP's own
    /// explanation — which distinguishes a wrong module API from a missing file, and is the sentence
    /// an operator actually needs.
    ///
    /// The engine has already been stopped when this is returned: a refused start leaves nothing
    /// running.
    #[error(
        "the engine started but the extension{} the host declared ({}) did not load, so every \
         request would fail on the functions they register; PHP's own explanation: {}",
        if missing.len() == 1 { "" } else { "s" },
        missing.join(", "),
        if log.trim().is_empty() {
            "none was recorded, which means the extension was never opened".to_string()
        } else {
            log.trim().to_string()
        }
    )]
    ExtensionNotLoaded {
        /// The declared names the engine did not register.
        missing: Vec<String>,
        /// PHP's lifecycle log, which says why.
        log: String,
    },

    /// `php_request_startup()` failed: the body could not be parsed, or a module's RINIT bailed out.
    /// No request is active afterwards.
    #[error("PHP request startup failed; the request body could not be parsed")]
    RequestStartup,

    /// The calling thread never attached to the engine.
    #[error("this thread is not attached to the PHP engine")]
    NotAttached,

    /// A second thread asked to attach to a non-thread-safe engine.
    ///
    /// An NTS engine has one interpreter and one set of globals, so a second lane cannot be given
    /// its own executor — it would share the first one's. This is reported rather than silently
    /// accepted because the failure it replaces is intermittent response corruption.
    #[error(
        "this PHP engine is not thread safe and already has its one thread; build PHP with \
         --enable-zts to serve concurrent lanes, or run one process per lane"
    )]
    ThreadTaken,

    /// A string contained an interior NUL byte.
    #[error("{0} contains a NUL byte")]
    BadString(&'static str),
}

// ---------------------------------------------------------------------------
// FFI surface
// ---------------------------------------------------------------------------

/// Mirrors `vphp_request_info` in `shim/volucer_php.h`.
#[repr(C)]
struct RawRequestInfo {
    method: *const c_char,
    uri: *const c_char,
    query_string: *const c_char,
    content_type: *const c_char,
    cookie: *const c_char,
    body: *const c_char,
    body_len: usize,
    path_translated: *const c_char,
    server_keys: *const *const c_char,
    server_vals: *const *const c_char,
    server_count: usize,
    timeout_seconds: c_long,
    body_streamed: c_int,
    content_length: std::os::raw::c_longlong,
}

/// Pulls a per-request body in chunks instead of reading a buffer. Mirrors `vphp_body_source`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BodySource {
    /// Fills up to `count` bytes: > 0 bytes read, 0 end, -2 too large, -3 timed out, -1 error.
    pub read_body: Option<unsafe extern "C" fn(*mut c_char, usize, *mut c_void) -> c_long>,
    pub context: *mut c_void,
}

/// The C shim's return codes. Kept in sync with `vphp_outcome` in `shim/volucer_php.h`.
mod rc {
    #![allow(dead_code)]
    pub const OK: std::os::raw::c_int = 0;
    pub const STARTUP_FAILED: std::os::raw::c_int = -1;
    pub const EXIT: std::os::raw::c_int = -2;
    pub const BAILOUT: std::os::raw::c_int = -3;
    pub const TIMEOUT: std::os::raw::c_int = -4;
    pub const NO_ENGINE: std::os::raw::c_int = -5;
    pub const NOT_ATTACHED: std::os::raw::c_int = -6;
    pub const NO_REQUEST: std::os::raw::c_int = -7;
    /// A second thread asked to attach to a non-thread-safe engine. See
    /// [`Error::ThreadTaken`](super::Error::ThreadTaken).
    pub const THREAD_TAKEN: std::os::raw::c_int = -8;
    /// The streamed request body failed before the script could use it.
    pub const BODY_ERROR: std::os::raw::c_int = -9;
}

/// The C shim, when PHP is linked into this build.
#[allow(dead_code)]
mod ffi {
    use super::RawRequestInfo;
    use std::os::raw::{c_char, c_int};

    // `link_name` keeps the Rust names identical to the stub module, so the forwarding macro can
    // address either backend with one spelling.
    extern "C" {
        #[link_name = "vphp_engine_start"]
        pub fn engine_start() -> c_int;
        #[link_name = "vphp_engine_stop"]
        pub fn engine_stop();
        #[link_name = "vphp_version"]
        pub fn version() -> *const c_char;
        #[link_name = "vphp_is_thread_safe"]
        pub fn is_thread_safe() -> c_int;
        #[link_name = "vphp_module_api"]
        pub fn module_api() -> c_int;
        #[link_name = "vphp_sqlite_memstatus_result"]
        pub fn sqlite_memstatus_result() -> c_int;
        #[link_name = "vphp_last_error"]
        pub fn last_error() -> *const c_char;
        #[link_name = "vphp_set_log_sink"]
        pub fn set_log_sink(sink: Option<extern "C" fn(*const c_char, usize)>);
        #[link_name = "vphp_set_ini_entries"]
        pub fn set_ini_entries(ini: *const c_char) -> c_int;
        #[link_name = "vphp_ini_set"]
        pub fn ini_set(name: *const c_char, value: *const c_char, stage: c_int) -> c_int;

        #[link_name = "vphp_thread_attach"]
        pub fn thread_attach() -> c_int;
        #[link_name = "vphp_adopt_after_fork"]
        pub fn adopt_after_fork() -> c_int;
        #[link_name = "vphp_thread_detach"]
        pub fn thread_detach();

        #[link_name = "vphp_request_begin"]
        pub fn request_begin(info: *const RawRequestInfo) -> c_int;
        #[link_name = "vphp_request_execute"]
        pub fn request_execute(filename: *const c_char) -> c_int;
        #[link_name = "vphp_execute"]
        pub fn execute(filename: *const c_char, info: *const RawRequestInfo) -> c_int;
        #[link_name = "vphp_execute_streaming"]
        pub fn execute_streaming(
            filename: *const c_char,
            info: *const RawRequestInfo,
            source: *const super::BodySource,
        ) -> c_int;
        #[link_name = "vphp_body_error_status"]
        pub fn body_error_status() -> c_int;
        #[link_name = "vphp_request_finish"]
        pub fn request_finish() -> c_int;

        #[link_name = "vphp_response_valid"]
        pub fn response_valid() -> c_int;
        #[link_name = "vphp_response_body"]
        pub fn response_body(out_len: *mut usize) -> *const c_char;
        #[link_name = "vphp_response_status"]
        pub fn response_status() -> c_int;
        #[link_name = "vphp_response_header_count"]
        pub fn response_header_count() -> usize;
        #[link_name = "vphp_response_header"]
        pub fn response_header(
            index: usize,
            name: *mut *const c_char,
            name_len: *mut usize,
            value: *mut *const c_char,
            value_len: *mut usize,
        ) -> c_int;
        #[link_name = "vphp_request_log"]
        pub fn request_log(out_len: *mut usize) -> *const c_char;
        #[link_name = "vphp_request_had_fatal"]
        pub fn request_had_fatal() -> c_int;
        #[link_name = "vphp_lifecycle_log"]
        pub fn lifecycle_log(out_len: *mut usize) -> *const c_char;
        #[link_name = "vphp_lifecycle_report"]
        pub fn lifecycle_report(out_len: *mut usize) -> *const c_char;
        #[link_name = "vphp_missing_extensions"]
        pub fn missing_extensions(out_len: *mut usize) -> *const c_char;

        #[link_name = "vphp_worker_run"]
        pub fn worker_run(entrypoint: *const c_char, ops: *const super::RawWorkerOps) -> c_int;
        #[link_name = "vphp_worker_supported"]
        pub fn worker_supported() -> c_int;
    }
}

/// The same surface with no engine behind it.
///
/// Every entry point answers "there is no engine" rather than pretending to work, which is what
/// keeps a build without a PHP SDK from looking like a passing test.
#[allow(dead_code)]
mod stub {
    use super::rc;
    use super::RawRequestInfo;
    use std::os::raw::{c_char, c_int};

    pub extern "C" fn engine_start() -> c_int {
        rc::NO_ENGINE
    }
    pub extern "C" fn engine_stop() {}
    pub extern "C" fn is_thread_safe() -> c_int {
        0
    }
    pub extern "C" fn module_api() -> c_int {
        0
    }
    pub extern "C" fn sqlite_memstatus_result() -> c_int {
        -1
    }
    pub extern "C" fn set_log_sink(_sink: Option<extern "C" fn(*const c_char, usize)>) {}
    pub extern "C" fn set_ini_entries(_ini: *const c_char) -> c_int {
        -1
    }
    pub extern "C" fn ini_set(_n: *const c_char, _v: *const c_char, _s: c_int) -> c_int {
        -1
    }
    pub extern "C" fn thread_attach() -> c_int {
        rc::NO_ENGINE
    }
    pub extern "C" fn adopt_after_fork() -> c_int {
        rc::NO_ENGINE
    }
    pub extern "C" fn thread_detach() {}
    pub extern "C" fn request_begin(_info: *const RawRequestInfo) -> c_int {
        rc::NO_ENGINE
    }
    pub extern "C" fn request_execute(_f: *const c_char) -> c_int {
        rc::NO_ENGINE
    }
    pub extern "C" fn execute(_f: *const c_char, _i: *const RawRequestInfo) -> c_int {
        rc::NO_ENGINE
    }
    pub extern "C" fn execute_streaming(
        _f: *const c_char,
        _i: *const RawRequestInfo,
        _s: *const super::BodySource,
    ) -> c_int {
        rc::NO_ENGINE
    }
    pub extern "C" fn body_error_status() -> c_int {
        0
    }
    pub extern "C" fn request_finish() -> c_int {
        0
    }
    pub extern "C" fn response_valid() -> c_int {
        0
    }
    pub extern "C" fn response_status() -> c_int {
        0
    }
    pub extern "C" fn response_header_count() -> usize {
        0
    }
    pub extern "C" fn request_had_fatal() -> c_int {
        0
    }
    pub extern "C" fn lifecycle_log(_out_len: *mut usize) -> *const c_char {
        std::ptr::null()
    }
    pub extern "C" fn lifecycle_report(_out_len: *mut usize) -> *const c_char {
        std::ptr::null()
    }
    pub extern "C" fn missing_extensions(_out_len: *mut usize) -> *const c_char {
        std::ptr::null()
    }
    pub extern "C" fn worker_run(
        _entrypoint: *const c_char,
        _ops: *const super::RawWorkerOps,
    ) -> c_int {
        rc::NO_ENGINE
    }
    pub extern "C" fn worker_supported() -> c_int {
        0
    }
}

// A safe facade over the two backends.
//
// Every `unsafe` in this crate lives here or in the two modules above, so "which calls can break the
// process" is a handful of screens rather than a property to be checked at each call site.
#[allow(dead_code)]
mod shim {
    use std::os::raw::{c_char, c_int};

    use super::RawRequestInfo;

    /// The engine is started once, on one thread; the shim never stores a pointer it was not given
    /// for the duration of a call, and returns only pointers into its own thread-local buffers,
    /// which the callers copy before the next request.
    #[cfg(php_linked)]
    macro_rules! forward {
        ($($name:ident($($arg:ident : $ty:ty),*) $(-> $ret:ty)?),* $(,)?) => {
            $(
                pub fn $name($($arg: $ty),*) $(-> $ret)? {
                    // SAFETY: see the module comment.
                    unsafe { super::ffi::$name($($arg),*) }
                }
            )*
        };
    }

    #[cfg(not(php_linked))]
    macro_rules! forward {
        ($($name:ident($($arg:ident : $ty:ty),*) $(-> $ret:ty)?),* $(,)?) => {
            $(
                pub fn $name($($arg: $ty),*) $(-> $ret)? {
                    $(
                        let _ = $arg;
                    )*
                    super::stub::$name($($arg),*)
                }
            )*
        };
    }

    forward! {
        engine_start() -> c_int,
        engine_stop(),
        is_thread_safe() -> c_int,
        module_api() -> c_int,
        sqlite_memstatus_result() -> c_int,
        set_log_sink(sink: Option<extern "C" fn(*const c_char, usize)>),
        set_ini_entries(ini: *const c_char) -> c_int,
        ini_set(name: *const c_char, value: *const c_char, stage: c_int) -> c_int,
        thread_attach() -> c_int,
        adopt_after_fork() -> c_int,
        thread_detach(),
        request_begin(info: *const RawRequestInfo) -> c_int,
        request_execute(filename: *const c_char) -> c_int,
        execute(filename: *const c_char, info: *const RawRequestInfo) -> c_int,
        execute_streaming(filename: *const c_char, info: *const RawRequestInfo, source: *const super::BodySource) -> c_int,
        body_error_status() -> c_int,
        request_finish() -> c_int,
        response_valid() -> c_int,
        response_status() -> c_int,
        response_header_count() -> usize,
        request_had_fatal() -> c_int,
        lifecycle_log(out_len: *mut usize) -> *const c_char,
        lifecycle_report(out_len: *mut usize) -> *const c_char,
        missing_extensions(out_len: *mut usize) -> *const c_char,
    }

    /// Worker-mode entry points. Hand-written rather than added to the `forward!` list because the
    /// stub crate cannot name `RawWorkerOps` through the macro's `$ty` matcher without importing it
    /// twice, and two lines are clearer than a macro exception.
    #[cfg(php_linked)]
    pub fn worker_run(entrypoint: *const c_char, ops: *const super::RawWorkerOps) -> c_int {
        // SAFETY: the caller promises both pointers are valid for the call; `run_worker` owns the
        // ops table it passes here.
        unsafe { super::ffi::worker_run(entrypoint, ops) }
    }

    #[cfg(not(php_linked))]
    pub fn worker_run(entrypoint: *const c_char, ops: *const super::RawWorkerOps) -> c_int {
        super::stub::worker_run(entrypoint, ops)
    }

    #[cfg(php_linked)]
    pub fn worker_supported() -> c_int {
        // SAFETY: no arguments, no state.
        unsafe { super::ffi::worker_supported() }
    }

    #[cfg(not(php_linked))]
    pub fn worker_supported() -> c_int {
        super::stub::worker_supported()
    }

    /// The PHP version string, or the stub marker.
    pub fn version() -> String {
        #[cfg(php_linked)]
        // SAFETY: the shim returns a static NUL-terminated string.
        unsafe {
            super::cstr(super::ffi::version())
        }
        #[cfg(not(php_linked))]
        {
            "0.0.0 (stub)".to_string()
        }
    }

    /// The calling thread never attached to the engine.
    pub const NOT_ATTACHED: c_int = super::rc::NOT_ATTACHED;

    /// A second thread asked to attach to a non-thread-safe engine.
    ///
    /// Re-exported so [`Handle::attach`] can name it without reaching into `rc`, and so a test can
    /// assert the specific code rather than "some failure".
    pub const VPHP_THREAD_TAKEN: c_int = super::rc::THREAD_TAKEN;

    /// Why the last start failed, or the stub explanation.
    pub fn last_error() -> String {
        #[cfg(php_linked)]
        // SAFETY: the shim returns a pointer to its own static buffer.
        unsafe {
            super::cstr(super::ffi::last_error())
        }
        #[cfg(not(php_linked))]
        {
            "no PHP engine linked at build time".to_string()
        }
    }

    /// Copy the captured body out of the shim's reusable buffer.
    pub fn response_body() -> Vec<u8> {
        #[cfg(php_linked)]
        {
            let mut len = 0usize;
            // SAFETY: the shim returns its thread-local buffer plus its length; the bytes are
            // copied here, so nothing outlives the call.
            unsafe {
                let ptr = super::ffi::response_body(&mut len);
                if ptr.is_null() || len == 0 {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(ptr.cast::<u8>(), len).to_vec()
                }
            }
        }
        #[cfg(not(php_linked))]
        {
            Vec::new()
        }
    }

    /// Fetch one captured header, as owned strings.
    pub fn response_header(index: usize) -> Option<(String, String)> {
        #[cfg(php_linked)]
        {
            let mut name: *const c_char = std::ptr::null();
            let mut name_len = 0usize;
            let mut value: *const c_char = std::ptr::null();
            let mut value_len = 0usize;
            // SAFETY: the pointers written here index into the shim's header buffer, valid until the
            // next request on this thread, and are copied immediately.
            let found = unsafe {
                super::ffi::response_header(
                    index,
                    &mut name,
                    &mut name_len,
                    &mut value,
                    &mut value_len,
                )
            };
            if found == 0 {
                return None;
            }
            // SAFETY: as above; read only within the reported lengths.
            unsafe {
                let name = std::slice::from_raw_parts(name.cast::<u8>(), name_len);
                let value = std::slice::from_raw_parts(value.cast::<u8>(), value_len);
                Some((
                    String::from_utf8_lossy(name).into_owned(),
                    String::from_utf8_lossy(value).into_owned(),
                ))
            }
        }
        #[cfg(not(php_linked))]
        {
            let _ = index;
            None
        }
    }

    /// Copy this request's PHP log lines out of the shim's buffer.
    pub fn request_log() -> String {
        #[cfg(php_linked)]
        {
            let mut len = 0usize;
            // SAFETY: same contract as the body.
            unsafe {
                let ptr = super::ffi::request_log(&mut len);
                if ptr.is_null() || len == 0 {
                    String::new()
                } else {
                    let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), len);
                    String::from_utf8_lossy(bytes).into_owned()
                }
            }
        }
        #[cfg(not(php_linked))]
        {
            String::new()
        }
    }

    /// Copy the lines PHP produced outside any request out of the shim's buffer.
    pub fn lifecycle_text() -> String {
        // `len` lives inside the `php_linked` block so the stub build has no unused `mut`, which the
        // plain `CI` job compiles and would otherwise warn about.
        #[cfg(php_linked)]
        {
            let mut len = 0usize;
            // SAFETY: same contract as the request log: the shim owns the buffer and this copies it.
            unsafe {
                let ptr = super::ffi::lifecycle_log(&mut len);
                if ptr.is_null() || len == 0 {
                    String::new()
                } else {
                    let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), len);
                    String::from_utf8_lossy(bytes).into_owned()
                }
            }
        }
        #[cfg(not(php_linked))]
        {
            String::new()
        }
    }

    /// The declared extension names the engine did not register, one per line.
    pub fn missing_extension_names() -> String {
        #[cfg(php_linked)]
        {
            let mut len = 0usize;
            // SAFETY: the shim owns the buffer and this copies it.
            unsafe {
                let ptr = super::ffi::missing_extensions(&mut len);
                if ptr.is_null() || len == 0 {
                    String::new()
                } else {
                    let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), len);
                    String::from_utf8_lossy(bytes).into_owned()
                }
            }
        }
        #[cfg(not(php_linked))]
        {
            String::new()
        }
    }

    /// Copy the engine's own lifecycle report out of the shim's buffer.
    pub fn lifecycle_report_text() -> String {
        #[cfg(php_linked)]
        {
            let mut len = 0usize;
            // SAFETY: the shim owns the buffer and this copies it.
            unsafe {
                let ptr = super::ffi::lifecycle_report(&mut len);
                if ptr.is_null() || len == 0 {
                    String::new()
                } else {
                    let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), len);
                    String::from_utf8_lossy(bytes).into_owned()
                }
            }
        }
        #[cfg(not(php_linked))]
        {
            String::new()
        }
    }
}

/// # Safety
///
/// `ptr` must be NUL-terminated, or null.
#[cfg(php_linked)]
use std::ffi::CStr;

#[cfg(php_linked)]
unsafe fn cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    CStr::from_ptr(ptr).to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

static LOG_SINK: OnceLock<fn(&str)> = OnceLock::new();

extern "C" fn forward_log(message: *const c_char, len: usize) {
    if message.is_null() || len == 0 {
        return;
    }
    // SAFETY: PHP hands over a pointer and a length into its own buffer for the duration of the
    // call; the sink copies out immediately.
    let bytes = unsafe { std::slice::from_raw_parts(message.cast::<u8>(), len) };
    if let Some(sink) = LOG_SINK.get() {
        if let Ok(text) = std::str::from_utf8(bytes) {
            sink(text.trim_end_matches('\n'));
        }
    }
}

/// The single PHP engine that may exist in this process.
///
/// Starting one installs process-wide state, so there is at most one and a second
/// [`Engine::start`] is refused.
///
/// `Engine` is `Send + Sync` as a handle: a supervisor can keep it in an `Arc`, a `OnceLock` or its
/// own struct. What must run on the thread that started the engine is the *stop* — module MSHUTDOWN
/// reads that thread's PHP globals — and that is a documented requirement on [`Engine::stop`] and on
/// [`Drop`], not a property of the type. Encoding it in the type would make the engine unusable from
/// exactly the places it belongs, while still not preventing a wrong-thread stop.
pub struct Engine {
    /// Whether this handle started the engine and is therefore responsible for stopping it.
    ///
    /// The distinction is load-bearing: `Drop` stops the engine, so a handle that did *not* start it
    /// must not stop it. When a failed `start()` still produced a handle, dropping it called
    /// `engine_stop()` on the engine another handle was using, and the next PHP allocation died on a
    /// corrupted heap — a crash hundreds of instructions away from its cause.
    owned: bool,
}

impl Drop for Engine {
    /// Stop the engine unless the owner already called [`Engine::stop`].
    ///
    /// Without this, a host that returns early on an error leaves the shim believing the engine is
    /// live, so a later [`Engine::start`] in the same process is refused for no visible reason.
    fn drop(&mut self) {
        if self.owned {
            shim::engine_stop();
        }
    }
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("version", &Self::version())
            .field("thread_safe", &Self::is_thread_safe())
            .field("module_api", &Self::module_api())
            .finish()
    }
}

impl Engine {
    /// Start PHP in this process.
    ///
    /// # Errors
    ///
    /// [`Error::NoEngine`] when this build has no engine linked, [`Error::Startup`] when PHP refuses
    /// to start (the message names the cause), [`Error::AlreadyStarted`] when one is already
    /// running, or [`Error::ExtensionNotLoaded`] when an extension the host declared did not load.
    ///
    /// # Why a declared extension that did not load is an error, not a warning
    ///
    /// PHP's own behaviour is to warn and carry on, and for a web server that is defensible: the
    /// operator reads the log and fixes the ini. For a plugin it is the worst possible shape,
    /// because the engine came up, requests were served, and the *application* failed later on a
    /// missing function that has nothing to do with the code being debugged. The host declared the
    /// extension at the one moment it could still be refused, so refusing there is what turns a
    /// mystery into a sentence.
    ///
    /// Measured: a real 8.4 extension (`bz2`) selected under an 8.5 engine. PHP reported
    /// `Unable to initialize module / Module compiled with module API=20240924 / PHP compiled with
    /// module API=20250925`, and with stock ini that text was *displayed* — into the body of the next
    /// request. This check and the seeded `log_errors=1` are why it is now
    /// [`Error::ExtensionNotLoaded`] with the engine's own explanation attached.
    ///
    /// The engine is stopped before the error is returned, so the process is not left holding a
    /// running engine behind a failed start.
    pub fn start() -> Result<Self, Error> {
        if shim::engine_start() == rc::OK {
            let engine = Engine { owned: true };
            if let Err(err) = engine.verify_declared_extensions() {
                engine.stop();
                return Err(err);
            }
            return Ok(engine);
        }
        if !LINKED {
            return Err(Error::NoEngine);
        }
        let message = shim::last_error();
        // The engine is already running in this process, started by someone else. This handle does
        // not own it, so it must not tear it down — see the note on `owned`.
        if message.contains("already") {
            Err(Error::AlreadyStarted)
        } else {
            Err(Error::Startup(message))
        }
    }

    /// Compare what the host declared with `extension=` against what the engine registered.
    ///
    /// Split out of [`Engine::start`] so the check has one job and can be skipped by a caller that
    /// deliberately tolerates a missing extension — which is what the tests do when an optional
    /// fixture could not be built.
    fn verify_declared_extensions(&self) -> Result<(), Error> {
        let missing = shim::missing_extension_names();
        if missing.is_empty() {
            return Ok(());
        }
        Err(Error::ExtensionNotLoaded {
            missing: missing.lines().map(str::to_owned).collect(),
            log: shim::lifecycle_text(),
        })
    }

    /// The PHP version string, for example `"8.5.13"`.
    #[must_use]
    pub fn version() -> String {
        shim::version()
    }

    /// Everything PHP reported outside a request: module startup, a shared extension that would not
    /// load, and module shutdown.
    ///
    /// **This is where a failed extension goes**, and it is why the crate seeds its own error-reporting
    /// defaults. With PHP's stock ini a module that fails at startup is *displayed* rather than
    /// logged, and "display" for this SAPI means the response buffer — so the message was measured
    /// arriving as HTML in the body of the next request. Now it lands here instead, and the engine
    /// refuses to start when an extension the host asked for did not load (see
    /// [`Engine::start`]).
    ///
    /// Empty is the normal answer for an engine that loaded everything it was told to.
    ///
    /// Reading it does not clear it: the buffer belongs to the process, so a supervisor that wants a
    /// startup report can read it at any time afterwards.
    #[must_use]
    pub fn lifecycle_log() -> String {
        shim::lifecycle_text()
    }

    /// What the engine itself did, one line per lifecycle event.
    ///
    /// ```text
    /// started php 8.5.13, module api 20250925, zts, 60 modules loaded
    /// declared extension did not load: bz2
    /// stopped php 8.5.13, 60 modules shut down
    /// ```
    ///
    /// **[`Engine::lifecycle_log`] and this answer different questions.** That one is what PHP
    /// *reported* — a warning, an extension that would not load. This is the **boundary**: started,
    /// declared-but-absent, stopped. It is never cleared, so it can be read after [`Engine::stop`],
    /// which is the only moment a supervisor can ask "did the last stop complete". PHP's own messages
    /// say nothing when everything went well, so without this "no news" and "the stop never ran" are
    /// indistinguishable.
    ///
    /// A stop that completed but had a module bail out says so, and that matters because every module
    /// after the bailing one never ran.
    ///
    /// Not forwarded to the log sink: the sink belongs to PHP's error stream. Read it explicitly.
    #[must_use]
    pub fn lifecycle_report() -> String {
        shim::lifecycle_report_text()
    }

    /// Whether the engine was built with Zend Thread Safety.
    #[must_use]
    pub fn is_thread_safe() -> bool {
        shim::is_thread_safe() != 0
    }

    /// The Zend module API number the engine was built against. An extension `.so` must have been
    /// compiled against the same number, or loading it fails.
    #[must_use]
    pub fn module_api() -> i32 {
        shim::module_api()
    }

    /// Outcome of the SQLite tuning done during [`Engine::start`]: `sqlite3_config(SQLITE_CONFIG_MEMSTATUS,
    /// 0)`, which removes the process-wide allocator mutex SQLite otherwise takes on every
    /// allocation (see `vphp_tune_sqlite` in `shim/volucer_php.c`).
    ///
    /// `0` = memory statistics are off; a positive SQLite error code = the call was refused (`21`
    /// = `SQLITE_MISUSE`: SQLite was initialized before engine startup); `-1` = no engine has
    /// started yet, or this build has no SQLite inside the engine (always `-1` in stub mode, and on
    /// Windows where `pdo_sqlite.dll` links its own SQLite).
    ///
    /// Off, not merely untested: with the statistics on, every `sqlite3_malloc()` takes
    /// `SQLITE_MUTEX_STATIC_MEM`, so ZTS lanes in one process serialise on it — measured on a
    /// SQLite-backed page, 7,554 rps against 12,200 with them off at 12 lanes.
    #[must_use]
    pub fn sqlite_memstatus_result() -> i32 {
        shim::sqlite_memstatus_result()
    }

    /// Route PHP's error-log lines to `sink`.
    ///
    /// The first call installs it and later calls are ignored, because the engine lives for the
    /// process and so does its sink.
    pub fn set_log_sink(sink: fn(&str)) {
        let _ = LOG_SINK.set(sink);
        shim::set_log_sink(Some(forward_log));
    }

    /// php.ini lines for the engine (`"key=value\n..."`).
    ///
    /// Must be called before [`Engine::start`]: PHP parses these at the end of `php_init_config()`,
    /// which runs inside module startup, so a later call has no effect. This is how a
    /// `PHP_INI_SYSTEM` directive such as `extension_dir` or `opcache.memory_consumption` is set.
    ///
    /// The syntax is validated here, in the module that owns it: a directive line without `=` is
    /// one PHP logs and ignores, so it would otherwise survive to production as tuning that never
    /// applied.
    ///
    /// # Errors
    ///
    /// [`Error::BadString`] on an interior NUL, [`Error::Startup`] when a line is not `key=value`,
    /// a comment or a section header, or when the override is too large.
    pub fn set_ini_entries(ini: &str) -> Result<(), Error> {
        for (index, line) in ini.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with(';')
                || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            {
                continue;
            }
            if !trimmed.contains('=') {
                return Err(Error::Startup(format!(
                    "configuration line {} is {trimmed:?}, which is not key=value or a comment; \
                     PHP would log it and ignore it",
                    index + 1
                )));
            }
        }
        let ini = CString::new(ini).map_err(|_| Error::BadString("ini entries"))?;
        if shim::set_ini_entries(ini.as_ptr()) == 0 {
            Ok(())
        } else {
            Err(Error::Startup(shim::last_error()))
        }
    }

    /// Set one INI directive on the running engine at `ZEND_INI_STAGE_RUNTIME`.
    ///
    /// Only a directive PHP marks `PHP_INI_ALL` or `PHP_INI_USER` is accepted here. A
    /// `PHP_INI_SYSTEM` directive must go through [`Engine::set_ini_entries`] before start, and PHP
    /// refuses it at this stage rather than silently ignoring it.
    ///
    /// # Errors
    ///
    /// [`Error::BadString`] on an interior NUL, [`Error::NoEngine`] without an engine,
    /// [`Error::Startup`] when PHP refuses the directive.
    pub fn set_ini(name: &str, value: &str) -> Result<(), Error> {
        let name_c = CString::new(name).map_err(|_| Error::BadString("ini name"))?;
        let value_c = CString::new(value).map_err(|_| Error::BadString("ini value"))?;
        // 1 == ZEND_INI_STAGE_RUNTIME
        if shim::ini_set(name_c.as_ptr(), value_c.as_ptr(), 1) == 0 {
            return Ok(());
        }
        if !LINKED {
            return Err(Error::NoEngine);
        }
        Err(Error::Startup(format!(
            "PHP refused {name}={value} at run time; a PHP_INI_SYSTEM directive needs \
             set_ini_entries before start"
        )))
    }

    /// Attach the calling thread to the engine.
    ///
    /// # Errors
    ///
    /// [`Error::NoEngine`] when nothing is linked.
    pub fn attach(&self) -> Result<Thread, Error> {
        self.handle().attach()
    }

    /// A `Send + Sync` token for attaching on other threads.
    #[must_use]
    pub fn handle(&self) -> Handle {
        Handle { _private: () }
    }

    /// Stop PHP, on the thread that started it.
    ///
    /// Every [`Thread`] must already be dropped first: module shutdown runs each module's MSHUTDOWN,
    /// and those read thread-local globals. Dropping the engine does this too, so calling `stop` is
    /// about ordering rather than about correctness.
    pub fn stop(mut self) {
        self.owned = false;
        shim::engine_stop();
    }
}

/// A `Send + Sync` token that lets another thread attach to the running engine.
///
/// This exists so the ownership constraint is expressed where it belongs: the engine cannot be
/// started twice, but any thread may serve requests through a handle.
#[derive(Debug, Clone, Copy)]
pub struct Handle {
    _private: (),
}

impl Handle {
    /// Attach the calling thread to the engine.
    ///
    /// # Errors
    ///
    /// [`Error::NoEngine`] when nothing is linked, [`Error::Startup`] when TSRM refuses.
    pub fn attach(self) -> Result<Thread, Error> {
        match shim::thread_attach() {
            0 => Ok(Thread {
                _not_send: PhantomData,
            }),
            _ if !LINKED => Err(Error::NoEngine),
            // A distinct error rather than `Startup`, because a host's correct response to this is
            // configuration (use a ZTS engine, or one process per lane), not a retry or a restart.
            shim::VPHP_THREAD_TAKEN => Err(Error::ThreadTaken),
            _ => Err(Error::Startup(shim::last_error())),
        }
    }
}

// ---------------------------------------------------------------------------
// Thread
// ---------------------------------------------------------------------------

/// A thread attached to the engine. Requests run on whichever thread holds one.
///
/// Not `Send`: attachment is per-thread state in PHP, so a token that moved to another thread would
/// describe a registration that does not exist there.
pub struct Thread {
    _not_send: PhantomData<*const ()>,
}

impl Thread {
    /// Run one script and collect its response.
    ///
    /// The request is started, executed and shut down before this returns, so a caller cannot
    /// accidentally leave a request open.
    ///
    /// # Errors
    ///
    /// [`Error::RequestStartup`] when PHP could not start the request, [`Error::NoEngine`],
    /// or [`Error::NotAttached`].
    pub fn execute(
        &self,
        script: impl AsRef<Path>,
        request: &Request<'_>,
    ) -> Result<Response, Error> {
        execute_attached(script, request)
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        shim::thread_detach();
    }
}

/// Run one script on a thread that is already attached to the engine.
///
/// This exists for hosts that manage attachment themselves — a C ABI layer cannot hold a Rust
/// [`Thread`] token across calls, so it attaches once per lane and then executes repeatedly. Calling
/// it on a thread that never attached is reported as [`Error::NotAttached`] rather than attempted.
///
/// The request is started, executed and shut down before this returns, exactly as
/// [`Thread::execute`] does.
///
/// # Errors
///
/// The same set [`Thread::execute`] reports.
pub fn execute_attached(
    script: impl AsRef<Path>,
    request: &Request<'_>,
) -> Result<Response, Error> {
    let script = to_cstring(script.as_ref().as_os_str(), "script path")?;
    let prepared = request.prepare()?.with_path(&script);

    let code = shim::execute(script.as_ptr(), &prepared.raw);
    // The shim tears a half-started request down itself, so a failure here needs no unwinding.
    match code {
        rc::NO_ENGINE => Err(Error::NoEngine),
        rc::NOT_ATTACHED => Err(Error::NotAttached),
        rc::STARTUP_FAILED => Err(Error::RequestStartup),
        other => {
            let response = Response::capture(outcome_from(other));
            // Eager teardown: destructors, session writes and extension RSHUTDOWNs then happen
            // before the next request instead of inside it. A deferred shutdown is how a session
            // lock ends up blocking a later request on another thread.
            shim::request_finish();
            Ok(response)
        }
    }
}

/// Run one script with the request body pulled through `source` in chunks.
///
/// `content_length` is the length the client declared, or `-1` when it declared none. PHP's native
/// body parsing (rfc1867 multipart into `$_POST`/`$_FILES`, urlencoded forms, `php://input`) reads
/// from `source` through the SAPI's `read_post`, so memory stays bounded by chunks instead of
/// `server.max_body`.
///
/// A body failure returns `Ok` with [`Outcome::BodyError`] and a 413/408/502 synthetic response.
///
/// # Errors
///
/// The same set [`execute_attached`] reports.
pub fn execute_attached_streaming(
    script: impl AsRef<Path>,
    request: &Request<'_>,
    content_length: i64,
    source: &BodySource,
) -> Result<Response, Error> {
    let script = to_cstring(script.as_ref().as_os_str(), "script path")?;
    let mut prepared = request.prepare()?.with_path(&script);
    prepared.raw.body_streamed = 1;
    prepared.raw.content_length = content_length as std::os::raw::c_longlong;

    let copied = *source;
    let code = shim::execute_streaming(script.as_ptr(), &prepared.raw, &copied);
    match code {
        rc::NO_ENGINE => Err(Error::NoEngine),
        rc::NOT_ATTACHED => Err(Error::NotAttached),
        rc::STARTUP_FAILED => Err(Error::RequestStartup),
        rc::BODY_ERROR => {
            // The shim either shut the request down itself (startup failure) or left it active
            // (failure while the script ran); finish_request is idempotent.
            shim::request_finish();
            Ok(body_error_response(shim::body_error_status()))
        }
        other => {
            let response = Response::capture(outcome_from(other));
            shim::request_finish();
            Ok(response)
        }
    }
}

fn body_error_response(status: c_int) -> Response {
    let (status, text) = match status {
        413 => (413u16, "Request Entity Too Large"),
        408 => (408u16, "Request Timeout"),
        _ => (502u16, "Bad Gateway"),
    };
    Response {
        outcome: Outcome::BodyError,
        status,
        headers: vec![(
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        )],
        body: text.as_bytes().to_vec(),
        log: String::new(),
        had_fatal: false,
    }
}

/// Run one script and capture its response **without** shutting the request down yet.
///
/// Returns the captured [`Response`]; the PHP request remains active on this thread until
/// [`finish_request`] is called. The point is to let a host render and put the answer on the wire
/// *while* the interpreter runs destructors, `RSHUTDOWN` and the INI restore — what php-fpm's
/// `fastcgi_finish_request()` gives — instead of serialising teardown with the client write.
///
/// Every successful call must be paired with exactly one [`finish_request`] on the same thread
/// before the next request begins. `shim::request_begin` also closes a request still open, so a
/// missed call is not corruption; it is only a missed overlap.
///
/// # Errors
///
/// The same set [`execute_attached`] reports.
pub fn execute_attached_deferred(
    script: impl AsRef<Path>,
    request: &Request<'_>,
) -> Result<Response, Error> {
    let script = to_cstring(script.as_ref().as_os_str(), "script path")?;
    let prepared = request.prepare()?.with_path(&script);

    let code = shim::request_begin(&prepared.raw);
    if code != rc::OK {
        return Err(match code {
            rc::NO_ENGINE => Error::NoEngine,
            rc::NOT_ATTACHED => Error::NotAttached,
            _ => Error::RequestStartup,
        });
    }
    let code = shim::request_execute(script.as_ptr());
    match code {
        rc::NO_ENGINE => {
            shim::request_finish();
            Err(Error::NoEngine)
        }
        rc::NOT_ATTACHED => {
            shim::request_finish();
            Err(Error::NotAttached)
        }
        rc::NO_REQUEST => {
            shim::request_finish();
            Err(Error::RequestStartup)
        }
        other => {
            // **The request's C strings must outlive this call.** `SG(request_info)` keeps the
            // pointers `prepared` handed it — method, URI, query, content type, cookie, the
            // path-translated script, the server-key and server-value arrays — and
            // `php_request_shutdown()` reads them (`sapi_deactivate()` drains any unread body
            // through `g_body` and every extension's RSHUTDOWN may read `SG(request_info)`). They
            // lived on this stack frame and were freed when it returned; a deferred request keeps
            // them alive on the thread until `finish_request()` has torn the request down.
            DEFERRED.with(|slot| *slot.borrow_mut() = Some((prepared, script)));
            Ok(Response::capture(outcome_from(other)))
        }
    }
}

thread_local! {
    /// The strings a deferred request handed the engine, kept alive until it is finished.
    ///
    /// `PreparedRequest`'s own `raw` points into its `CString` fields and into the script
    /// `CString`, and moving the tuple into this slot does not move those heap buffers. A plain
    /// `RefCell` rather than `Mutex`: a request is open on one thread and closed on the same one.
    static DEFERRED: std::cell::RefCell<Option<(PreparedRequest, CString)>> =
        const { std::cell::RefCell::new(None) };
}

/// Tear down the request left open by [`execute_attached_deferred`] on this thread.
///
/// Returns `true` when a request was active and has been shut down, `false` when there was none —
/// which is the case for an eager module and for a host that called this twice. Idempotent by
/// construction: the shim reports whether it finished anything.
pub fn finish_request() -> bool {
    let finished = shim::request_finish() != 0;
    // Released only after the shim has finished: until then `SG(request_info)` still points at them.
    DEFERRED.with(|slot| *slot.borrow_mut() = None);
    finished
}

/// Detach the calling thread from the engine, releasing its PHP state.
///
/// The counterpart to [`Handle::attach`] for hosts that attach per lane and then call
/// [`execute_attached`] repeatedly. Idempotent, and a no-op on a thread that never attached.
pub fn detach_current_thread() {
    shim::thread_detach();
}

/// Why a forking host cannot use a thread-safe engine, as the message an operator gets.
///
/// # Why a predicate rather than a check in place
///
/// The refusal is a decision about *two* facts — the engine's thread model and the fact that a
/// process was forked — and it is the one rule of the fork-per-connection mode that a wrong answer
/// destroys rather than degrades. A forked ZTS child inherits TSRM's thread table, whose mutexes may
/// be held by threads that do not exist in the child, so it can deadlock in `ts_resource()` before it
/// serves anything, or corrupt the inherited globals. Neither looks like a configuration error.
///
/// Returning a `Result` from an always-compiled function is what makes that checkable **on every
/// platform**, including Windows, where the fork mode itself does not exist. A message inlined at a
/// call site inside `#[cfg(unix)]` would be asserted by nothing on the platform that cannot run it,
/// and an untested refusal is how a guard silently stops guarding.
///
/// # Errors
///
/// `Err` with an actionable message when `thread_safe` is true.
pub fn fork_requires_nts(thread_safe: bool) -> Result<(), String> {
    if !thread_safe {
        return Ok(());
    }
    Err(
        "this mode requires an NTS engine: a forked thread-safe child inherits TSRM's thread table, \
         whose locks may be held by threads the child does not have, so it can deadlock before it \
         serves anything. Build the engine with --disable-zts, or use the language-protocol host \
         for a ZTS engine"
            .to_string(),
    )
}

/// Why the fork-per-connection mode is unavailable, or `None` when this build has it.
///
/// The binary's own refusal and this answer come from the same place, so a test can check the two
/// platform-dependent causes — a non-Unix target, and a Unix target built without the feature —
/// without running a binary that cannot start.
#[must_use]
pub fn serve_unavailable_reason_for_test() -> Option<String> {
    if cfg!(all(unix, feature = "serve")) {
        None
    } else if cfg!(not(unix)) {
        Some(
            "--serve is not available in this build: it needs Unix, for fork(). Use --listen for \
             the language-protocol host."
                .to_string(),
        )
    } else {
        Some(
            "--serve is not available in this build: it was compiled without the `serve` feature. \
             Use --listen, or build with `--features host,serve`."
                .to_string(),
        )
    }
}

/// Adopt an engine this process inherited through `fork()`.
///
/// Call it in the **child**, once, before [`Handle::attach`] or any request.
///
/// # When it is required, stated precisely
///
/// The engine records ownership two ways: the thread identity that may attach (NTS), and the per-lane
/// state of whatever request was in flight. Which of those a child inherits correctly depends on
/// **which thread forked**:
///
/// - **Forked on the engine's own thread** — the arrangement `--serve` uses, where the master boots
///   PHP on the thread that accepts — the child's thread has the same identity, and nothing is
///   half-finished at that moment. Serving without this call therefore works, and that is measured,
///   not assumed: this repository's own `serve` suite passes with adoption removed.
/// - **Forked on any other thread** — a master that accepts on one thread while another booted the
///   engine, or a `fork()` taken while a request is in flight — the child's thread is not the owner,
///   so `Engine::attach` fails with [`Error::ThreadTaken`] and nothing can serve at all.
///
/// So this is not a formality to satisfy a guard; it is what makes the mode independent of *which*
/// thread happened to fork. It also discards the inherited output buffers, which a child forked
/// mid-request would otherwise append its first response to.
///
/// # NTS only
///
/// A ZTS engine is refused. The child inherits TSRM's thread table, whose mutexes may be held by
/// threads that do not exist in the child, and a ZTS engine does not need `fork()` in the first place:
/// it already serves concurrent lanes in one process. Refusing is the honest answer, and
/// [`Engine::is_thread_safe`] is how a host decides which mode it is in.
///
/// # Errors
///
/// [`Error::NoEngine`] when nothing is running, [`Error::Startup`] in the parent process, on a
/// platform without `fork()`, or under ZTS. The message says which.
pub fn adopt_after_fork() -> Result<(), Error> {
    match shim::adopt_after_fork() {
        rc::OK => Ok(()),
        rc::NO_ENGINE => Err(Error::NoEngine),
        _ => Err(Error::Startup(shim::last_error())),
    }
}

/// Adopt an inherited NTS engine directly through the shim (the module ABI entry point).
pub fn adopt_after_fork_raw() -> Result<(), Error> {
    adopt_after_fork()
}

// ---------------------------------------------------------------------------
// Worker mode
// ---------------------------------------------------------------------------

/// A borrowed name/value pair, mirroring `vm_pair` in the module header.
///
/// Public because a host reading a [`WorkerResponse`] receives these; the strings they point at are
/// valid for the duration of the `send_response` call only.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct WorkerPair {
    /// The name. Not NUL-terminated; `name_len` is authoritative.
    pub name: *const c_char,
    /// The name's byte length.
    pub name_len: usize,
    /// The value. Not NUL-terminated; `value_len` is authoritative.
    pub value: *const c_char,
    /// The value's byte length.
    pub value_len: usize,
}

impl WorkerPair {
    /// The pair as text, or `("", "")` when either pointer is NULL.
    ///
    /// # Safety
    ///
    /// Both pointers must be valid for their lengths.
    pub unsafe fn as_strs(&self) -> (&str, &str) {
        // SAFETY: the caller promised the ranges.
        unsafe {
            (
                ctext(self.name, self.name_len),
                ctext(self.value, self.value_len),
            )
        }
    }
}

/// The WebSocket event an embedded worker request reports.
///
/// The kind values match the `VM_WS_*` constants in the module header; zero means no event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WebSocketEvent {
    /// The connection's registry id.
    pub connection: u64,
    /// [`Self::OPEN`], [`Self::MESSAGE`], [`Self::CLOSE`], or zero for no event.
    pub kind: u8,
    /// Whether a `message` arrived as a binary frame.
    pub binary: bool,
}

impl WebSocketEvent {
    pub const OPEN: u8 = 1;
    pub const MESSAGE: u8 = 2;
    pub const CLOSE: u8 = 3;
}

/// One HTTP request handed to a resident worker lane.
///
/// Mirrors `vphp_worker_request` in the shim, field for field — including the two `WorkerPair`
/// arrays rather than parallel key/value pointers. Every string is borrowed from the caller and must
/// outlive the iteration: it has to stay alive until the matching [`WorkerOps::send_response`] has
/// returned, because the accessors a PHP script calls read it while the script runs.
/// One HTTP request a host hands to a resident worker lane.
///
/// # Owned, not borrowed
///
/// Unlike the per-request path's [`Request`], which lives for the duration of one call, a worker's
/// request has to stay readable while the script runs and until `send_response` returns. So this owns its
/// data: the strings and the body are `'static` here because the host builds them fresh per request, and
/// [`run_worker`] moves them into storage that outlives both callbacks.
///
/// Build one with [`WorkerRequest::builder`].
#[derive(Debug, Default, Clone)]
pub struct WorkerRequest {
    method: String,
    uri: String,
    path: String,
    query: String,
    content_type: Option<String>,
    cookie: Option<String>,
    body: Vec<u8>,
    /// `$_SERVER` entries.
    server: Vec<(String, String)>,
    /// The request headers, separately from `server`.
    headers: Vec<(String, String)>,
    /// The WebSocket event this request reports, if any.
    websocket: Option<WebSocketEvent>,
    /// Whether the body is pulled through [`WorkerOps::read_body`] instead of held in `body`.
    body_streamed: bool,
}

impl WorkerRequest {
    /// Start building a request.
    #[must_use]
    pub fn builder() -> WorkerRequestBuilder {
        WorkerRequestBuilder::default()
    }

    /// Replace the `$_SERVER` and header pairs wholesale.
    ///
    /// For a caller that already has both lists as owned data — the C ABI layer, which reads two pair arrays
    /// off a struct rather than calling a builder method per entry. A caller building a request by hand has
    /// [`WorkerRequestBuilder::server`] and [`WorkerRequestBuilder::header`], which cannot be given a
    /// half-built list.
    pub fn set_pairs(&mut self, server: Vec<(String, String)>, headers: Vec<(String, String)>) {
        self.server = server;
        self.headers = headers;
    }
}

/// Build a [`WorkerRequest`] field by field.
///
/// Named methods rather than a positional constructor, for the reason the per-request builder exists: a
/// URI and a path are both `&str`, and a positional call site is one silent swap away from routing on the
/// wrong one.
#[derive(Debug, Default)]
pub struct WorkerRequestBuilder {
    method: String,
    uri: String,
    path: String,
    query: String,
    content_type: Option<String>,
    cookie: Option<String>,
    body: Vec<u8>,
    server: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    websocket: Option<WebSocketEvent>,
    body_streamed: bool,
}

impl WorkerRequestBuilder {
    /// The HTTP method.
    #[must_use]
    pub fn method(mut self, method: &str) -> Self {
        self.method = method.to_string();
        self
    }

    /// The whole request target, path and query.
    #[must_use]
    pub fn uri(mut self, uri: &str) -> Self {
        self.uri = uri.to_string();
        self
    }

    /// The path, without a query string.
    ///
    /// Defaults to the URI up to its `?` when not set, because every caller that has a URI and forgets
    /// this means exactly that, and a router matching on an empty path would be a silent 404 rather than a
    /// compile error.
    #[must_use]
    pub fn path(mut self, path: &str) -> Self {
        self.path = path.to_string();
        self
    }

    /// The raw query string, without the leading `?`.
    #[must_use]
    pub fn query(mut self, query: &str) -> Self {
        self.query = query.to_string();
        self
    }

    /// `Content-Type`, or absent when there is no body to parse.
    #[must_use]
    pub fn content_type(mut self, content_type: &str) -> Self {
        self.content_type = Some(content_type.to_string());
        self
    }

    /// The raw `Cookie` header value.
    #[must_use]
    pub fn cookie(mut self, cookie: &str) -> Self {
        self.cookie = Some(cookie.to_string());
        self
    }

    /// The whole request body.
    #[must_use]
    pub fn body(mut self, body: &[u8]) -> Self {
        self.body = body.to_vec();
        self
    }

    /// Mark the body as streamed: pulled through [`WorkerOps::read_body`] instead of `body`.
    #[must_use]
    pub fn body_streamed(mut self, streamed: bool) -> Self {
        self.body_streamed = streamed;
        self
    }

    /// One `$_SERVER`-style entry.
    #[must_use]
    pub fn server(mut self, name: &str, value: &str) -> Self {
        self.server.push((name.to_string(), value.to_string()));
        self
    }

    /// Every `$_SERVER`-style entry at once.
    #[must_use]
    pub fn server_pairs(mut self, server: &[(&str, &str)]) -> Self {
        self.server.extend(
            server
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        );
        self
    }

    /// One request header.
    #[must_use]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// The WebSocket event this request reports.
    #[must_use]
    pub fn websocket(mut self, event: WebSocketEvent) -> Self {
        self.websocket = Some(event);
        self
    }

    /// Build the request.
    #[must_use]
    pub fn build(self) -> WorkerRequest {
        // Derived rather than defaulted, so a URI-only caller still gets a path a router can match.
        let path = if self.path.is_empty() {
            self.uri.split('?').next().unwrap_or("").to_string()
        } else {
            self.path
        };
        let query = if self.query.is_empty() {
            self.uri
                .split_once('?')
                .map(|(_, query)| query.to_string())
                .unwrap_or_default()
        } else {
            self.query
        };
        WorkerRequest {
            method: if self.method.is_empty() {
                "GET".to_string()
            } else {
                self.method
            },
            uri: self.uri,
            path,
            query,
            content_type: self.content_type,
            cookie: self.cookie,
            body: self.body,
            server: self.server,
            headers: self.headers,
            websocket: self.websocket,
            body_streamed: self.body_streamed,
        }
    }
}

/// One response a worker lane produced, borrowed for the duration of the callback.
///
/// Mirrors `vphp_worker_response`: a status, an array of header pairs in the order the script
/// produced them, and the body.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct WorkerResponse {
    /// The HTTP status the script chose.
    pub status: c_int,
    /// The header pairs, in the order the script produced them.
    pub headers: *const WorkerPair,
    /// How many headers `headers` holds.
    pub header_count: usize,
    /// The body.
    pub body: *const c_char,
    /// The body's byte length.
    pub body_len: usize,
}

impl WorkerResponse {
    /// The body as bytes. Empty when the script produced none.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        if self.body.is_null() || self.body_len == 0 {
            return &[];
        }
        // SAFETY: the module promises a valid buffer of this length for the call.
        unsafe { std::slice::from_raw_parts(self.body.cast::<u8>(), self.body_len) }
    }

    /// The headers, in the order the script produced them.
    ///
    /// Repeats are preserved rather than collapsed into a map, because two `Set-Cookie` headers are
    /// a normal response and a map would silently keep one of them.
    #[must_use]
    pub fn headers(&self) -> Vec<(&str, &str)> {
        if self.header_count == 0 || self.headers.is_null() {
            return Vec::new();
        }
        // SAFETY: the module promises an array of `header_count` pairs valid for the call.
        let pairs = unsafe { std::slice::from_raw_parts(self.headers, self.header_count) };
        pairs.iter().map(|pair| unsafe { pair.as_strs() }).collect()
    }
}

/// Read a `(ptr, len)` string the module borrows for the duration of a callback.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes, or NULL with a zero length.
unsafe fn ctext<'a>(ptr: *const c_char, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    // SAFETY: the caller promised the range.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).unwrap_or("<not utf-8>")
}

/// The C form of a request: what crosses the ABI, pointing into an [`OwnedRequest`] — or, on the
/// borrowed path, into storage the host keeps alive for the iteration.
///
/// Never constructed by hand outside this module — [`OwnedRequest::view`] builds it — because a
/// `BorrowedWorkerRequest` whose pointers do not refer to something alive is a use-after-free the type
/// system cannot catch.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct BorrowedWorkerRequest {
    pub method: *const c_char,
    pub method_len: usize,
    pub uri: *const c_char,
    pub uri_len: usize,
    pub path: *const c_char,
    pub path_len: usize,
    pub query: *const c_char,
    pub query_len: usize,
    pub content_type: *const c_char,
    pub content_type_len: usize,
    pub cookie: *const c_char,
    pub cookie_len: usize,
    pub body: *const c_char,
    pub body_len: usize,
    pub server: *const WorkerPair,
    pub server_count: usize,
    pub headers: *const WorkerPair,
    pub header_count: usize,
    pub ws_connection: u64,
    pub ws_kind: std::ffi::c_int,
    pub ws_binary: std::ffi::c_int,
    pub body_streamed: std::ffi::c_int,
}

/// The callbacks a host publishes for one worker lane.
///
/// # Why this is a trait rather than a pair of `extern "C"` functions the caller writes
///
/// A host written in Rust would otherwise have to write two `extern "C"` functions, keep its own state
/// alive behind an `Arc` cast to `void *`, and keep a request's backing strings alive across two
/// separate calls with PHP running in between. The trampolines below do all three, once and correctly.
///
/// # The lifetime rule, made a type
///
/// The ABI says a request's strings must stay valid until that request's `send_response` returns. A
/// worker therefore cannot hand out borrowed pointers the way the per-request path can: the request it
/// passes to PHP has to own its data for the whole iteration.
///
/// So [`take_request`](WorkerOps::take_request) returns a [`WorkerRequest`] built from **owned**
/// data, and this crate moves it into a slot that lives until the matching [`send_response`]. A host
/// that forgets to keep something alive cannot: there is nothing borrowed to forget.
///
/// # Contract
///
/// - Neither method may unwind. A panic crossing into C is undefined behaviour, so the trampolines
///   catch one: a panicking `take_request` is reported as a host failure (`-1`, ending the lane) and a
///   panicking `send_response` drops that response.
/// - `take_request` blocks. It is called from inside PHP on a plain OS thread with no async runtime in
///   scope, and that is where an idle lane waits.
/// - Returning `None` ends the lane's loop. That is a drain, a recycle, or shutdown — the host decides,
///   because only it knows why it stopped handing out work.
/// - `send_response` is called at most once per request.
pub trait WorkerOps: Send + Sync {
    /// Block until the next request is routed to this lane, or `None` to end the loop.
    fn take_request(&self) -> Option<WorkerRequest>;

    /// Deliver one response.
    ///
    /// `response` borrows data this crate owns for the duration of the call only, so a host that needs
    /// the body past this point must copy it.
    fn send_response(&self, response: &WorkerResponse);

    /// Pull up to `max` bytes of a streamed request body: `Ok(Some(bytes))`, `Ok(None)` at the
    /// end, or `Err(code)` (-2 too large, -3 timed out, -1 read error). Default: unsupported.
    fn read_body(&self, _max: usize) -> Result<Option<Vec<u8>>, i32> {
        Err(-1)
    }

    /// Open a streamed response: `1` accepted, `0` host buffers the whole body, negative on
    /// error. Default: unsupported.
    fn open_response(&self, _status: i32, _headers: &[(String, String)]) -> i32 {
        -1
    }

    /// Write one response chunk: `1` written, `0` receiver gone, negative on error.
    fn write_response_chunk(&self, _chunk: &[u8]) -> i32 {
        -1
    }

    /// Finish the streamed response opened by [`Self::open_response`].
    fn end_response(&self, _complete: bool) {}
}

/// One request's owned backing storage, plus the [`AbiWorkerRequest`] that points into it.
///
/// # Why this is a struct rather than a `WorkerRequest`
///
/// A [`WorkerRequest`] is the *ABI* shape: raw pointers and lengths. What a host actually returns from
/// `take_request` is *data*, and someone has to keep it alive. This is that someone. It is built once
/// per request and dropped when the answer has been delivered, which is exactly the ABI's lifetime.
struct OwnedRequest {
    method: std::ffi::CString,
    uri: std::ffi::CString,
    path: std::ffi::CString,
    query: std::ffi::CString,
    content_type: Option<std::ffi::CString>,
    cookie: Option<std::ffi::CString>,
    body: Vec<u8>,
    /// The strings the pair arrays point at. Never read directly — their addresses are the point, and
    /// dropping them would invalidate every pointer in [`OwnedRequest::server`].
    #[allow(dead_code)]
    server_strings: Vec<(std::ffi::CString, std::ffi::CString)>,
    #[allow(dead_code)]
    header_strings: Vec<(std::ffi::CString, std::ffi::CString)>,
    server: Vec<WorkerPair>,
    headers: Vec<WorkerPair>,
    websocket: Option<WebSocketEvent>,
    body_streamed: bool,
}

impl OwnedRequest {
    /// Take ownership of a request's fields and build the ABI view over them.
    ///
    /// # Errors
    ///
    /// The field name, when it contains a NUL and therefore cannot cross a C string.
    fn new(request: WorkerRequest) -> Result<Self, String> {
        let to_c = |field: &str, value: &[u8]| {
            std::ffi::CString::new(value)
                .map_err(|_| format!("the request's {field} contains a NUL"))
        };

        let pairs = |pairs: &[(String, String)]| -> Result<Vec<(std::ffi::CString, std::ffi::CString)>, String> {
            pairs
                .iter()
                .map(|(name, value)| {
                    Ok((
                        to_c("pair name", name.as_bytes())?,
                        to_c("pair value", value.as_bytes())?,
                    ))
                })
                .collect()
        };

        let method = to_c("method", request.method.as_bytes())?;
        let uri = to_c("uri", request.uri.as_bytes())?;
        let path = to_c("path", request.path.as_bytes())?;
        let query = to_c("query", request.query.as_bytes())?;
        let content_type = request
            .content_type
            .as_deref()
            .map(|value| to_c("content_type", value.as_bytes()))
            .transpose()?;
        let cookie = request
            .cookie
            .as_deref()
            .map(|value| to_c("cookie", value.as_bytes()))
            .transpose()?;

        let server_strings = pairs(&request.server)?;
        let header_strings = pairs(&request.headers)?;

        // Built from the vectors above and never rebuilt, so the pointers stay valid for as long as this
        // struct lives — which is the whole contract.
        let to_abi = |strings: &[(std::ffi::CString, std::ffi::CString)]| -> Vec<WorkerPair> {
            strings
                .iter()
                .map(|(name, value)| WorkerPair {
                    name: name.as_ptr(),
                    name_len: name.as_bytes().len(),
                    value: value.as_ptr(),
                    value_len: value.as_bytes().len(),
                })
                .collect()
        };
        let server = to_abi(&server_strings);
        let headers = to_abi(&header_strings);

        Ok(Self {
            method,
            uri,
            path,
            query,
            content_type,
            cookie,
            body: request.body.to_vec(),
            server_strings,
            header_strings,
            server,
            headers,
            websocket: request.websocket,
            body_streamed: request.body_streamed,
        })
    }

    /// The borrowed view the module reads.
    fn view(&self) -> BorrowedWorkerRequest {
        let websocket = self.websocket.unwrap_or_default();
        BorrowedWorkerRequest {
            method: self.method.as_ptr(),
            method_len: self.method.as_bytes().len(),
            uri: self.uri.as_ptr(),
            uri_len: self.uri.as_bytes().len(),
            path: self.path.as_ptr(),
            path_len: self.path.as_bytes().len(),
            query: self.query.as_ptr(),
            query_len: self.query.as_bytes().len(),
            content_type: self
                .content_type
                .as_ref()
                .map_or(std::ptr::null(), |v| v.as_ptr()),
            content_type_len: self.content_type.as_ref().map_or(0, |v| v.as_bytes().len()),
            cookie: self
                .cookie
                .as_ref()
                .map_or(std::ptr::null(), |v| v.as_ptr()),
            cookie_len: self.cookie.as_ref().map_or(0, |v| v.as_bytes().len()),
            body: if self.body_streamed || self.body.is_empty() {
                std::ptr::null()
            } else {
                self.body.as_ptr().cast()
            },
            body_len: if self.body_streamed {
                0
            } else {
                self.body.len()
            },
            server: self.server.as_ptr(),
            server_count: self.server.len(),
            headers: self.headers.as_ptr(),
            header_count: self.headers.len(),
            ws_connection: websocket.connection,
            ws_kind: std::ffi::c_int::from(websocket.kind),
            ws_binary: std::ffi::c_int::from(websocket.binary),
            body_streamed: std::ffi::c_int::from(self.body_streamed),
        }
    }
}

/// The `void *` a lane's callbacks receive: the host's ops and the storage of the request in flight.
///
/// A `&dyn WorkerOps` plus a `Mutex<Option<OwnedRequest>>`. The mutex is what makes the two callbacks
/// compose: `take_request` stores, `send_response` reads and clears. Both run on the same thread, so
/// there is no contention — it exists to make the hand-off between two separate `extern "C"` calls
/// expressible at all.
struct OpsContext<'a> {
    ops: &'a dyn WorkerOps,
    in_flight: Mutex<Option<OwnedRequest>>,
    /// The chunk handed to PHP by [`worker_trampoline_read`]; kept until the next read.
    body_chunk: Mutex<Vec<u8>>,
}

/// One host callback, kept out of C's way.
///
/// A panic must not cross into C: that is undefined behaviour, and a PHP thread unwinding through Rust
/// frames is a crash the host cannot diagnose.
unsafe extern "C" fn worker_trampoline_take(
    out: *mut BorrowedWorkerRequest,
    context: *mut c_void,
) -> c_int {
    if out.is_null() || context.is_null() {
        return -1;
    }
    // SAFETY: `context` is the `OpsContext` that `run_worker` created and has kept alive for the whole
    // call; `out` is a writable request the shim zeroed.
    let context = unsafe { &*(context as *const OpsContext<'_>) };
    let taken =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| context.ops.take_request()));
    let panicked = taken.is_err();
    let Some(request) = taken.ok().flatten() else {
        // A `None` is a drain; a panic is a host fault. They are reported differently so a lane's end is
        // not mistaken for a deliberate shutdown.
        return if panicked { -1 } else { 0 };
    };

    let owned = match OwnedRequest::new(request) {
        Ok(owned) => owned,
        Err(reason) => {
            // The request cannot cross the ABI at all — a NUL in a field. Reported as a host failure,
            // which ends the lane: continuing would answer the *next* request with this one's data.
            let _ = reason;
            return -1;
        }
    };
    let view = owned.view();
    *lock_ctx(&context.in_flight) = Some(owned);

    // SAFETY: `out` is non-NULL and writable, and `view`'s pointers refer to `owned`, which is now in the
    // context and lives until the matching `send_response`.
    unsafe { out.write(view) };
    1
}

unsafe extern "C" fn worker_trampoline_send(response: *const WorkerResponse, context: *mut c_void) {
    if response.is_null() || context.is_null() {
        return;
    }
    // SAFETY: as above; `response` is valid for this call.
    let context = unsafe { &*(context as *const OpsContext<'_>) };
    let response = unsafe { &*response };
    // A panicking `send_response` has already lost the response; letting it cross into C would also lose
    // the process.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        context.ops.send_response(response)
    }));
    // The request's storage is released only now, because the ABI says the module may keep reading it
    // until this callback returns.
    *lock_ctx(&context.in_flight) = None;
}

unsafe extern "C" fn worker_trampoline_read(
    data: *mut *const c_char,
    len: *mut usize,
    max: usize,
    context: *mut c_void,
) -> c_int {
    if data.is_null() || len.is_null() || context.is_null() {
        return -1;
    }
    // SAFETY: as in `worker_trampoline_take`.
    let context = unsafe { &*(context as *const OpsContext<'_>) };
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| context.ops.read_body(max)));
    match result {
        Ok(Ok(Some(bytes))) => {
            let mut slot = lock_ctx(&context.body_chunk);
            *slot = bytes;
            // SAFETY: `data`/`len` are non-NULL; the slice lives in the context until the next read.
            unsafe {
                *data = slot.as_ptr().cast();
                *len = slot.len();
            }
            1
        }
        Ok(Ok(None)) => 0,
        Ok(Err(code)) => code,
        Err(_) => -1,
    }
}

unsafe extern "C" fn worker_trampoline_open(
    status: c_int,
    headers: *const WorkerPair,
    header_count: usize,
    context: *mut c_void,
) -> c_int {
    if context.is_null() {
        return -1;
    }
    // SAFETY: as in `worker_trampoline_take`.
    let context = unsafe { &*(context as *const OpsContext<'_>) };
    let pairs: Vec<(String, String)> = if headers.is_null() || header_count == 0 {
        Vec::new()
    } else {
        // SAFETY: the module promises `header_count` valid pairs for this call.
        let slice = unsafe { std::slice::from_raw_parts(headers, header_count) };
        slice
            .iter()
            .map(|pair| {
                let (name, value) = unsafe { pair.as_strs() };
                (name.to_string(), value.to_string())
            })
            .collect()
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        context.ops.open_response(status, &pairs)
    })) {
        Ok(rc) => rc,
        Err(_) => -1,
    }
}

unsafe extern "C" fn worker_trampoline_write(
    data: *const c_char,
    len: usize,
    context: *mut c_void,
) -> c_int {
    if context.is_null() {
        return -1;
    }
    // SAFETY: as in `worker_trampoline_take`.
    let context = unsafe { &*(context as *const OpsContext<'_>) };
    // SAFETY: the module promises `len` valid bytes for this call.
    let chunk: &[u8] = if data.is_null() || len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) }
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        context.ops.write_response_chunk(chunk)
    })) {
        Ok(rc) => rc,
        Err(_) => -1,
    }
}

unsafe extern "C" fn worker_trampoline_end(complete: c_int, context: *mut c_void) {
    if context.is_null() {
        return;
    }
    // SAFETY: as in `worker_trampoline_take`.
    let context = unsafe { &*(context as *const OpsContext<'_>) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        context.ops.end_response(complete != 0)
    }));
}

/// Lock, treating a poisoned mutex as usable.
///
/// A panic inside a callback leaves the lock poisoned. Refusing every later request because one panicked
/// would turn a single failure into a dead lane, and the state behind this lock is a single `Option` with
/// nothing half-updatable in it.
fn lock_ctx<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The C form of a [`WorkerOps`] implementation.
#[repr(C)]
struct RawWorkerOps {
    take_request: Option<unsafe extern "C" fn(*mut BorrowedWorkerRequest, *mut c_void) -> c_int>,
    send_response: Option<unsafe extern "C" fn(*const WorkerResponse, *mut c_void)>,
    context: *mut c_void,
    read_body:
        Option<unsafe extern "C" fn(*mut *const c_char, *mut usize, usize, *mut c_void) -> c_int>,
    open_response:
        Option<unsafe extern "C" fn(c_int, *const WorkerPair, usize, *mut c_void) -> c_int>,
    write_response_chunk: Option<unsafe extern "C" fn(*const c_char, usize, *mut c_void) -> c_int>,
    end_response: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
}

/// A host's raw worker callbacks, called with borrowed pointers and no intermediate copy.
///
/// The C shim already speaks this shape: `vphp_worker_ops` is a `take_request` that fills a borrowed
/// descriptor and a `send_response` that reads one. [`WorkerOps`] wraps that in owned Rust values, which
/// is right for a host written in Rust and wrong for one that already keeps its request alive for the
/// whole iteration — a language module is exactly that host, and it was copying every field and every
/// header into `String`s only for this crate to copy them again into `CString`s.
///
/// So this is the second entry point: the host's pointers reach the shim as they are, and the host owns
/// the lifetime, which its own ABI contract states it does (a request's strings stay valid until that
/// request's `send_response` returns).
///
/// # Safety
///
/// The caller guarantees that every pointer in a `BorrowedWorkerRequest` it fills stays valid until the
/// matching `send_response` returns, and that neither callback unwinds.
#[repr(C)]
pub struct RawWorkerTable {
    /// Fill `out` with the next request, or return `0` to end the lane (negative on host failure).
    pub take_request:
        Option<unsafe extern "C" fn(*mut BorrowedWorkerRequest, *mut c_void) -> c_int>,
    /// Deliver one response.
    pub send_response: Option<unsafe extern "C" fn(*const WorkerResponse, *mut c_void)>,
    /// Passed back to both callbacks unchanged.
    pub context: *mut c_void,
    /// Pull the next request body chunk (see `vm_worker_ops` in the module header).
    pub read_body:
        Option<unsafe extern "C" fn(*mut *const c_char, *mut usize, usize, *mut c_void) -> c_int>,
    /// Open a streamed response.
    pub open_response:
        Option<unsafe extern "C" fn(c_int, *const WorkerPair, usize, *mut c_void) -> c_int>,
    /// Write one response chunk.
    pub write_response_chunk:
        Option<unsafe extern "C" fn(*const c_char, usize, *mut c_void) -> c_int>,
    /// Finish the streamed response.
    pub end_response: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
}

/// Whether this build can run worker lanes at all.
#[must_use]
pub fn worker_supported() -> bool {
    shim::worker_supported() != 0
}

/// Boot `entrypoint` once inside a resident PHP request and serve requests on this thread.
///
/// Blocks for the whole life of the lane. Attach the thread first ([`Handle::attach`] or
/// [`Engine::attach`]), and detach it afterwards as usual.
///
/// # Errors
///
/// [`Error::NoEngine`] when nothing started, [`Error::NotAttached`] when this thread never attached,
/// and [`Error::Startup`] when PHP could not start the resident request or the entrypoint could not
/// be compiled — in which case no request was served and the lane may be retried.
///
/// A clean loop end **and** a script that left `exit()` or a bailout behind both return `Ok`; the
/// [`Outcome`] says which. That matches this crate's per-request API, where the outcome is data and
/// only a `VM_ERR_*` is an error.
pub fn run_worker(entrypoint: impl AsRef<Path>, ops: &dyn WorkerOps) -> Result<Outcome, Error> {
    let entrypoint = to_cstring(entrypoint.as_ref().as_os_str(), "worker entrypoint")?;
    let context = OpsContext {
        ops,
        in_flight: Mutex::new(None),
        body_chunk: Mutex::new(Vec::new()),
    };
    let raw = RawWorkerOps {
        take_request: Some(worker_trampoline_take),
        send_response: Some(worker_trampoline_send),
        // The address of the borrow, valid for the whole call because `context` is a local that
        // outlives it. Never dereferenced after `run_worker` returns.
        context: (&context as *const OpsContext<'_>)
            .cast_mut()
            .cast::<c_void>(),
        read_body: Some(worker_trampoline_read),
        open_response: Some(worker_trampoline_open),
        write_response_chunk: Some(worker_trampoline_write),
        end_response: Some(worker_trampoline_end),
    };

    // SAFETY: `entrypoint` is a live C string and `raw` is a fully populated ops table whose
    // `context` outlives the call, which is the ABI's requirement. The `unsafe` is inside the shim
    // wrapper, which is where the one `unsafe` block for this entry point lives.
    let code = shim::worker_run(entrypoint.as_ptr(), &raw);
    match code {
        rc::NO_ENGINE => Err(Error::NoEngine),
        rc::NOT_ATTACHED => Err(Error::NotAttached),
        rc::STARTUP_FAILED => Err(Error::Startup(shim::last_error())),
        other => Ok(outcome_from(other)),
    }
}

/// [`run_worker`] with the host's own borrowed pointers — no copies on the way in.
///
/// # Safety
///
/// The caller keeps every pointer a `take_request` publishes valid until that request's `send_response`
/// returns, and both callbacks in `ops` obey the same contract as [`WorkerOps`]'s (no unwinding, no
/// re-entry).
pub unsafe fn run_worker_raw(
    entrypoint: impl AsRef<Path>,
    ops: &RawWorkerTable,
) -> Result<Outcome, Error> {
    let entrypoint = to_cstring(entrypoint.as_ref().as_os_str(), "worker entrypoint")?;
    // `RawWorkerTable` and `RawWorkerOps` are the same `#[repr(C)]` layout: the same three fields, in
    // the same order, with the same function-pointer types. `size_of` is asserted at compile time so a
    // later field added to one and not the other is a build error rather than a misread table.
    const _: () =
        assert!(std::mem::size_of::<RawWorkerTable>() == std::mem::size_of::<RawWorkerOps>());
    // SAFETY: equal size and field layout, both `#[repr(C)]`.
    let raw = unsafe { &*(ops as *const RawWorkerTable as *const RawWorkerOps) };
    let code = shim::worker_run(entrypoint.as_ptr(), raw);
    match code {
        rc::NO_ENGINE => Err(Error::NoEngine),
        rc::NOT_ATTACHED => Err(Error::NotAttached),
        rc::STARTUP_FAILED => Err(Error::Startup(shim::last_error())),
        other => Ok(outcome_from(other)),
    }
}

// ---------------------------------------------------------------------------
// Request / Response
// ---------------------------------------------------------------------------

/// One HTTP request as PHP will see it.
///
/// Every string is borrowed and only needs to live until [`Thread::execute`] returns; the shim keeps
/// PHP's own pointers into them for exactly that long.
#[derive(Debug, Default, Clone)]
pub struct Request<'a> {
    /// `"GET"`, `"POST"`, and so on.
    pub method: &'a str,
    /// The path, without a query string.
    pub uri: &'a str,
    /// The raw query string, without the leading `?`.
    pub query_string: &'a str,
    /// `Content-Type`, or `None` when the request has no body.
    ///
    /// This is what decides whether PHP parses a body at all, so `None` is a different claim from
    /// `Some("")`.
    pub content_type: Option<&'a str>,
    /// The raw `Cookie` header value.
    pub cookie: Option<&'a str>,
    /// The whole request body.
    pub body: &'a [u8],
    /// `$_SERVER` entries, as `(name, value)` pairs.
    pub server: Vec<(&'a str, &'a str)>,
    /// Wall-clock budget for the script. `None` means no limit.
    ///
    /// **This is the only way to set a budget, by design.** The engine's `max_execution_time`
    /// directive is inert here: on macOS PHP implements it with `setitimer`, which is process-wide,
    /// so a shared value cannot describe concurrent requests — the last request to write it would
    /// decide every lane's deadline. The shim therefore enforces the deadline per thread from this
    /// field, and a `php.ini` line alone does not limit anything. On the per-thread-timer build
    /// (ZTS on Linux/FreeBSD, or NTS) the shim arms PHP's own timer from this field and mirrors the
    /// value into `max_execution_time` so `ini_get()` reports it; on the macOS/Windows ZTS build a
    /// monitor thread delivers it. See the shim's `vphp_request_begin` and the request-timeouts
    /// note beside it.
    pub timeout: Option<u64>,
}

impl Request<'_> {
    /// Convert to the C struct, keeping every C string alive in the returned value.
    ///
    /// The ownership matters: the shim stores these pointers in PHP's `SG(request_info)` and keeps
    /// them until `php_request_shutdown()`, so they must outlive the call. A bare
    /// `RawRequestInfo` built from temporaries would dangle on the first request that has a body.
    fn prepare(&self) -> Result<PreparedRequest, Error> {
        let mut prepared = PreparedRequest {
            method: CString::new(self.method).map_err(|_| Error::BadString("method"))?,
            uri: CString::new(self.uri).map_err(|_| Error::BadString("uri"))?,
            query_string: CString::new(self.query_string)
                .map_err(|_| Error::BadString("query_string"))?,
            content_type: self
                .content_type
                .map(CString::new)
                .transpose()
                .map_err(|_| Error::BadString("content_type"))?,
            cookie: self
                .cookie
                .map(CString::new)
                .transpose()
                .map_err(|_| Error::BadString("cookie"))?,
            keys: Vec::with_capacity(self.server.len()),
            vals: Vec::with_capacity(self.server.len()),
            key_ptrs: Vec::new(),
            val_ptrs: Vec::new(),
            raw: RawRequestInfo {
                method: ptr::null(),
                uri: ptr::null(),
                query_string: ptr::null(),
                content_type: ptr::null(),
                cookie: ptr::null(),
                body: if self.body.is_empty() {
                    ptr::null()
                } else {
                    self.body.as_ptr().cast()
                },
                body_len: self.body.len(),
                path_translated: ptr::null(),
                server_keys: ptr::null(),
                server_vals: ptr::null(),
                server_count: 0,
                timeout_seconds: self
                    .timeout
                    .map_or(0, |t| c_long::try_from(t).unwrap_or(c_long::MAX)),
                body_streamed: 0,
                content_length: -1,
            },
        };

        for (key, value) in &self.server {
            prepared
                .keys
                .push(CString::new(*key).map_err(|_| Error::BadString("server variable name"))?);
            prepared
                .vals
                .push(CString::new(*value).map_err(|_| Error::BadString("server variable value"))?);
        }
        // The pointer arrays point into `keys`/`vals`, so they are built after both are complete and
        // never resized again.
        prepared.key_ptrs = prepared.keys.iter().map(|c| c.as_ptr()).collect();
        prepared.val_ptrs = prepared.vals.iter().map(|c| c.as_ptr()).collect();

        prepared.raw.method = prepared.method.as_ptr();
        prepared.raw.uri = prepared.uri.as_ptr();
        prepared.raw.query_string = prepared.query_string.as_ptr();
        // `None` must stay NULL: PHP uses NULL to mean "no body to parse", which is not the same as
        // a body with an empty content type.
        prepared.raw.content_type = prepared
            .content_type
            .as_ref()
            .map_or(ptr::null(), |c| c.as_ptr());
        prepared.raw.cookie = prepared.cookie.as_ref().map_or(ptr::null(), |c| c.as_ptr());
        prepared.raw.server_keys = prepared.key_ptrs.as_ptr();
        prepared.raw.server_vals = prepared.val_ptrs.as_ptr();
        prepared.raw.server_count = prepared.key_ptrs.len();

        Ok(prepared)
    }
}

/// A [`Request`] converted to C, owning the strings its pointers reference.
struct PreparedRequest {
    method: CString,
    uri: CString,
    query_string: CString,
    content_type: Option<CString>,
    cookie: Option<CString>,
    keys: Vec<CString>,
    vals: Vec<CString>,
    key_ptrs: Vec<*const c_char>,
    val_ptrs: Vec<*const c_char>,
    raw: RawRequestInfo,
}

impl PreparedRequest {
    /// Give the shim a path-translated value, which PHP reports as
    /// `$_SERVER['SCRIPT_FILENAME']`.
    fn with_path(mut self, path: &CString) -> Self {
        self.raw.path_translated = path.as_ptr();
        self
    }
}

/// A response copied out of PHP's buffers.
///
/// The copy is deliberate: the shim's buffers are reused by the next request on the same thread, so
/// handing out a slice into them would produce a response that changes underneath its reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// How the script ended.
    pub outcome: Outcome,
    /// The HTTP status. Forced to 500 for [`Outcome::Bailout`] and [`Outcome::Timeout`].
    pub status: u16,
    /// Response headers, in the order PHP produced them, with repeats preserved.
    pub headers: Vec<(String, String)>,
    /// The response body. Truncated when [`Outcome::body_is_trustworthy`] is false.
    pub body: Vec<u8>,
    /// PHP's error-log lines for this request.
    pub log: String,
    /// Whether PHP recorded a fatal-level error.
    pub had_fatal: bool,
}

impl Response {
    fn capture(outcome: Outcome) -> Self {
        let body = shim::response_body();

        // Every header is kept, repeats included and in the order PHP produced them: a response can
        // carry two Set-Cookie lines legitimately, and collapsing them would lose a cookie.
        let count = shim::response_header_count();
        let mut headers = Vec::with_capacity(count);
        for index in 0..count {
            if let Some(header) = shim::response_header(index) {
                headers.push(header);
            }
        }

        Response {
            outcome,
            status: u16::try_from(shim::response_status()).unwrap_or(500),
            headers,
            body,
            log: shim::request_log(),
            had_fatal: shim::request_had_fatal() != 0,
        }
    }

    /// The first value of `name`, compared case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

impl fmt::Display for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {:?} ({} bytes)",
            self.status,
            self.outcome,
            self.body.len()
        )
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Split a request target into the path PHP sees and the query string it parses.
///
/// A target with no `?` has no query string, which is *not* the same claim as an empty one: PHP
/// distinguishes `?` from nothing at all in `$_SERVER['QUERY_STRING']`.
#[cfg(any(feature = "host", all(unix, feature = "serve")))]
fn split_uri(uri: &str) -> (&str, &str) {
    match uri.split_once('?') {
        Some((path, query)) => (path, query),
        None => (uri, ""),
    }
}

/// The first value of a header, case-insensitively.
#[cfg(any(feature = "host", all(unix, feature = "serve")))]
fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The `$_SERVER` key a request header gets: `Host` -> `HTTP_HOST`, `Content-Type` ->
/// `CONTENT_TYPE`, `Content-Length` -> `CONTENT_LENGTH`.
#[cfg(any(feature = "host", all(unix, feature = "serve")))]
fn server_header_name(name: &str) -> String {
    if name.eq_ignore_ascii_case("content-type") {
        return "CONTENT_TYPE".to_string();
    }
    if name.eq_ignore_ascii_case("content-length") {
        return "CONTENT_LENGTH".to_string();
    }
    let mut out = String::with_capacity(5 + name.len());
    out.push_str("HTTP_");
    for character in name.chars() {
        out.push(match character {
            '-' => '_',
            other => other.to_ascii_uppercase(),
        });
    }
    out
}

fn outcome_from(code: c_int) -> Outcome {
    match code {
        rc::EXIT => Outcome::Exit,
        rc::BAILOUT => Outcome::Bailout,
        rc::TIMEOUT => Outcome::Timeout,
        rc::BODY_ERROR => Outcome::BodyError,
        _ => Outcome::Ok,
    }
}

fn to_cstring(value: &std::ffi::OsStr, what: &'static str) -> Result<CString, Error> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        CString::new(value.as_bytes()).map_err(|_| Error::BadString(what))
    }
    #[cfg(not(unix))]
    {
        CString::new(value.to_string_lossy().into_owned()).map_err(|_| Error::BadString(what))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_trust_covers_exit_but_not_bailout() {
        assert!(Outcome::Ok.body_is_trustworthy());
        assert!(Outcome::Exit.body_is_trustworthy());
        assert!(Outcome::Timeout.body_is_trustworthy());
        assert!(!Outcome::Bailout.body_is_trustworthy());
    }

    #[cfg(any(feature = "host", all(unix, feature = "serve")))]
    #[test]
    fn request_headers_get_php_server_names() {
        assert_eq!(server_header_name("Host"), "HTTP_HOST");
        assert_eq!(
            server_header_name("x-custom-header"),
            "HTTP_X_CUSTOM_HEADER"
        );
        assert_eq!(server_header_name("Content-Type"), "CONTENT_TYPE");
        assert_eq!(server_header_name("content-length"), "CONTENT_LENGTH");
        assert_eq!(split_uri("/a?b=1"), ("/a", "b=1"));
        assert_eq!(split_uri("/a"), ("/a", ""));
        let headers = vec![("Host".to_string(), "example.test".to_string())];
        assert_eq!(header_value(&headers, "host"), Some("example.test"));
    }

    #[test]
    fn header_lookup_ignores_case_and_finds_first() {
        let response = Response {
            outcome: Outcome::Ok,
            status: 200,
            headers: vec![
                ("Set-Cookie".into(), "a=1".into()),
                ("set-cookie".into(), "b=2".into()),
            ],
            body: Vec::new(),
            log: String::new(),
            had_fatal: false,
        };
        assert_eq!(response.header("SET-COOKIE"), Some("a=1"));
        assert_eq!(response.header("missing"), None);
    }

    // Runs in stub mode on a machine with no PHP, which is what makes the "no SDK" build meaningful
    // rather than merely compiling.
    #[test]
    fn stub_build_reports_no_engine_rather_than_pretending_to_work() {
        if LINKED {
            return;
        }
        assert!(matches!(Engine::start(), Err(Error::NoEngine)));
        assert_eq!(Engine::version(), "0.0.0 (stub)");
        assert!(!Engine::is_thread_safe());
    }

    #[test]
    fn a_request_with_no_interior_nul_converts_to_c() {
        let request = Request {
            method: "POST",
            uri: "/index.php",
            query_string: "a=1",
            content_type: Some("text/plain"),
            cookie: Some("session=abc"),
            body: b"body",
            server: vec![("A", "1"), ("B", "2")],
            timeout: Some(30),
        };
        let prepared = request.prepare().expect("converts");
        assert_eq!(prepared.raw.server_count, 2);
        assert_eq!(prepared.raw.body_len, 4);
        assert_eq!(prepared.raw.timeout_seconds, 30);
        assert!(!prepared.raw.content_type.is_null());
    }

    #[test]
    fn an_interior_nul_is_rejected_rather_than_truncated() {
        // Passing "a\0b" to C would silently become "a", so the conversion refuses it.
        let request = Request {
            method: "GET",
            uri: "/a\0b",
            ..Request::default()
        };
        assert!(matches!(request.prepare(), Err(Error::BadString("uri"))));
    }

    #[test]
    fn a_configuration_line_without_an_equals_sign_is_refused_before_the_engine_starts() {
        // PHP logs a malformed directive and serves the request anyway, so the module has to refuse
        // it itself: a tuning line that silently never applied is the failure this prevents.
        let error = Engine::set_ini_entries("opcache.enable=1\nopcache.enabl\n")
            .expect_err("a line with no `=` must be refused");
        let message = error.to_string();
        assert!(message.contains("not key=value"), "{message}");
        assert!(
            message.contains("line 2"),
            "the refusal names the line: {message}"
        );
    }

    #[test]
    fn comments_sections_and_blank_lines_are_allowed_in_the_configuration() {
        // The error names the bad line's position, which proves the comment, blank line and
        // section header before it were skipped rather than refused.
        let error = Engine::set_ini_entries("; comment\n\n[PHP]\nnot a directive\n")
            .expect_err("the malformed line is refused");
        let message = error.to_string();
        assert!(
            message.contains("line 4") && message.contains("not a directive"),
            "the bad line is named and numbered after the skipped lines: {message}"
        );
    }
}
