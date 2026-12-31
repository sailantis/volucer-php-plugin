//! `volucer_php` — the loadable PHP module.
//!
//! This crate is the whole of PHP's presence in a host process. It exports the C ABI in
//! [`shim/volucer_php_module.h`](shim/volucer_php_module.h) and contains no host logic: no sockets,
//! no configuration, no scheduling. A host loads it, starts one engine, attaches one thread per
//! lane, and calls [`vm_execute`] per request.
//!
//! # The one thing this crate adds
//!
//! [`volucer_php_ffi`] already does everything PHP-specific: the SAPI callbacks, the request
//! lifecycle, bailout containment, response capture. What it does *not* do is survive an FFI
//! boundary whose caller is a C ABI rather than Rust. Three obligations come with that, and each one
//! is the difference between a module that works and one that corrupts a process:
//!
//! 1. **No Rust type may cross the boundary.** The ABI carries pointers, lengths, integers and
//!    module-owned buffers. A `String`, `Vec`, `Result` or `&str` in a signature would make the
//!    contract depend on Rust's layout and version rather than on this header.
//! 2. **No panic may unwind into the host.** A panic crossing `extern "C"` is undefined behaviour;
//!    every entry point that can run plugin code wraps its body in [`catch_unwind`] and reports
//!    `VM_ERR_PANIC`.
//! 3. **Per-thread error text, not process-wide.** [`vm_last_error`] is documented as
//!    thread-local, so this crate keeps the ABI-level message — argument validation, panic reports —
//!    per thread.
//!
//! # Error/outcome split
//!
//! `vm_execute` returns `VM_OK` whenever a *response* exists, including one produced by `exit()` or
//! by a bailout: those are answers, not failures. `VM_ERR_*` means the host got nothing usable. A
//! host that folds the two together reports a fatal `exit()` as a transport failure and loses the
//! error page PHP produced.

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::mem::ManuallyDrop;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};

use volucer_php_ffi::{
    detach_current_thread, execute_attached, execute_attached_deferred, execute_attached_streaming,
    finish_request, run_worker_raw, worker_supported, Engine, Handle, Outcome, Request, Response,
};

/// The ABI this module implements. Mirrors `VM_ABI_VERSION` in the header.
pub const ABI_VERSION: c_int = 1;

/// The `VM_CAP_*` bits. Mirrors the header.
pub mod cap {
    /// `vm_worker_run` is exported and this engine can keep one request alive across many.
    pub const WORKER: u32 = 1;
    /// `vm_execute_deferred` and `vm_request_finish` are exported: an answer can be handed back
    /// while the interpreter's request is still open, and torn down afterwards.
    pub const DEFERRED_FINISH: u32 = 2;
    /// `vm_worker_request` has the trailing WebSocket fields and the envelope exposes them.
    pub const WEBSOCKET_EVENT: u32 = 4;
    /// `vm_execute_streaming` is exported and `vm_worker_request` has the trailing
    /// `body_streamed` field; streaming helpers are present on `vm_worker_ops`.
    pub const STREAM_REQUEST_BODY: u32 = 8;
    /// The module supports streamed responses over `vm_worker_ops`.
    pub const STREAM_RESPONSE: u32 = 16;
}

/// The `VM_OK`/`VM_ERR_*` and `VM_OUTCOME_*` values.
///
/// The header is the authority; this is a second expression of the same numbers rather than an
/// independent choice, so a mismatch is visible in one place.
mod rc {
    use std::ffi::c_int;

    pub const OK: c_int = 0;
    pub const ERR_NOT_STARTED: c_int = -1;
    pub const ERR_ALREADY_STARTED: c_int = -2;
    pub const ERR_START_FAILED: c_int = -3;
    pub const ERR_NOT_ATTACHED: c_int = -4;
    pub const ERR_REQUEST_STARTUP: c_int = -5;
    pub const ERR_BAD_ARGUMENT: c_int = -6;
    pub const ERR_PANIC: c_int = -7;
    pub const ERR_NO_ENGINE: c_int = -8;

    pub const OUTCOME_OK: c_int = 0;
    pub const OUTCOME_EXIT: c_int = -2;
    pub const OUTCOME_BAILOUT: c_int = -3;
    pub const OUTCOME_TIMEOUT: c_int = -4;
    pub const OUTCOME_BODY_ERROR: c_int = -5;
}

/// One borrowed name/value pair, as the header defines it.
#[repr(C)]
pub struct VmPair {
    pub name: *const c_char,
    pub name_len: usize,
    pub value: *const c_char,
    pub value_len: usize,
}

/// One request, as the header defines it.
#[repr(C)]
pub struct VmRequest {
    pub method: *const c_char,
    pub method_len: usize,
    pub uri: *const c_char,
    pub uri_len: usize,
    pub query: *const c_char,
    pub query_len: usize,
    pub content_type: *const c_char,
    pub content_type_len: usize,
    pub cookie: *const c_char,
    pub cookie_len: usize,
    pub body: *const c_char,
    pub body_len: usize,
    pub script: *const c_char,
    pub script_len: usize,
    pub server: *const VmPair,
    pub server_count: usize,
    pub timeout_seconds: c_long,
    pub body_streamed: c_int,
    pub content_length: std::os::raw::c_longlong,
}

/// Pulls a per-request body in chunks; mirrors `vm_body_source`.
pub use volucer_php_ffi::BodySource as VmBodySource;

/// One response header, as the header defines it. The same layout as a worker pair.
pub type VmHeader = volucer_php_ffi::WorkerPair;

/// One response, as the header defines it.
#[repr(C)]
pub struct VmResponse {
    pub outcome: c_int,
    pub status: c_int,
    pub body: *const c_char,
    pub body_len: usize,
    pub headers: *mut VmHeader,
    pub header_count: usize,
    pub log: *const c_char,
    pub log_len: usize,
    pub had_fatal: c_int,
    pub owner: *mut VmOwned,
}

/// What a [`VmResponse`] owns, and what [`vm_response_free`] releases.
///
/// The response struct is allocated by the host, so the buffers it points at cannot be freed by
/// dropping it. They live here instead, behind one pointer the host treats as opaque.
///
/// Field order matters: `headers` is declared after `header_storage` so it is dropped first, and the
/// whole struct is boxed before any pointer into it is taken.
///
/// `#[repr(C)]` and `pub` because the pointer appears in the exported [`VmResponse`]: a private type
/// in a `pub` field is a signature a C caller could not spell even though it never dereferences it.
#[repr(C)]
pub struct VmOwned {
    body: Vec<u8>,
    log: Vec<u8>,
    /// The header strings, kept individually because the C array points at *them*: a `Vec<CString>`
    /// that moves its elements would leave those pointers dangling.
    ///
    /// Read through [`VmOwned::headers_are_live`] in debug builds, which is what keeps the invariant
    /// checked rather than merely documented.
    header_storage: Vec<(CString, CString)>,
    /// The C array itself, allocated once and freed with the owner.
    headers: Vec<VmHeader>,
}

impl VmOwned {
    /// The number of headers this response actually exposes.
    ///
    /// The array and the strings are built together, so this is the assertion that they still agree:
    /// a mismatch means a pointer in `headers` points at a `CString` that no longer exists.
    fn header_count(&self) -> usize {
        assert_eq!(
            self.headers.len(),
            self.header_storage.len(),
            "response headers and their storage must stay in step"
        );
        self.headers.len()
    }
}

/// What `vm_start` needs.
#[repr(C)]
pub struct VmConfig {
    pub config: *const c_char,
    pub config_len: usize,
    pub log: Option<extern "C" fn(*const c_char, usize)>,
}

// ---------------------------------------------------------------------------
// Worker mode, as the header declares it
// ---------------------------------------------------------------------------

// The request and response structs are the FFI crate's own `#[repr(C)]` types re-exported rather
// than redeclared. Two declarations of one layout is how a field silently gains an offset: the
// module would convert between them, both would compile, and the only symptom would be a worker
// reading its method out of its cookie. See `tests/abi.rs` for the size and offset assertions that
// pin this against the header.
/// The C request the host fills, mirroring `vm_worker_request`.
pub use volucer_php_ffi::BorrowedWorkerRequest as VmWorkerRequest;
pub use volucer_php_ffi::WorkerPair;
/// One response a resident worker lane produced, mirroring `vm_worker_response`.
pub use volucer_php_ffi::WorkerResponse as VmWorkerResponse;

/// The callbacks a host publishes for one lane.
#[repr(C)]
pub struct VmWorkerOps {
    /// Block for the next request. `1` and a filled `out`, `0` to end the lane, `< 0` on failure.
    pub take_request: Option<unsafe extern "C" fn(*mut VmWorkerRequest, *mut c_void) -> c_int>,
    /// Deliver one response.
    pub send_response: Option<unsafe extern "C" fn(*const VmWorkerResponse, *mut c_void)>,
    /// Passed back to both unchanged.
    pub context: *mut c_void,
    /// Pull the next request body chunk: 1 chunk, 0 end, negative error.
    pub read_body:
        Option<unsafe extern "C" fn(*mut *const c_char, *mut usize, usize, *mut c_void) -> c_int>,
    /// Open a streamed response: 1 accepted, 0 buffer, negative error.
    pub open_response:
        Option<unsafe extern "C" fn(c_int, *const VmHeader, usize, *mut c_void) -> c_int>,
    /// Write one response chunk: 1 written, 0 receiver gone, negative error.
    pub write_response_chunk:
        Option<unsafe extern "C" fn(*const c_char, usize, *mut c_void) -> c_int>,
    /// Finish the streamed response; complete = 0 truncates.
    pub end_response: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
}

/// What the module is.
#[repr(C)]
pub struct VmIdentity {
    pub abi_version: c_int,
    pub linked: c_int,
    pub thread_safe: c_int,
    pub module_api: c_int,
    pub language: *const c_char,
    pub language_len: usize,
    pub version: *const c_char,
    pub version_len: usize,
}

const LANGUAGE: &[u8] = b"php";

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

thread_local! {
    /// This thread's last ABI-level error, for [`vm_last_error`].
    ///
    /// A `CString` rather than `String` because the pointer handed out has to stay valid until the
    /// next failing call on this thread.
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };

    /// The engine, on the thread that started it.
    ///
    /// A thread-local rather than a static because `Engine` is deliberately neither `Send` nor
    /// `Sync`: module shutdown reads the *starting* thread's PHP globals, so the value must not be
    /// reachable from anywhere else. The ABI's requirement that `vm_stop` run on the starting thread
    /// is what makes this access correct.
    ///
    /// **`ManuallyDrop`, and that is load-bearing.** A thread-local is destroyed when its thread
    /// exits, and `Engine::drop` calls `engine_stop()`. With a plain `Engine` here, a starting thread
    /// that finished without calling `vm_stop` would tear the engine down under every other lane —
    /// measured as a batch of `SIGSEGV`s and `no PHP engine` errors in the test suite, because each
    /// test runs on its own thread. The engine's life is the *process's*, ended only by `vm_stop`;
    /// a dead starting thread leaks PHP rather than corrupting it.
    static ENGINE: RefCell<Option<ManuallyDrop<Engine>>> = const { RefCell::new(None) };
}

/// Whether an engine is running.
///
/// A separate flag rather than "is the thread-local populated", because a lane thread cannot see the
/// starting thread's thread-local and must still answer `VM_ERR_NOT_STARTED`.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// The token lane threads attach through. `Handle` is `Send + Sync` by design.
///
/// An `RwLock` rather than a `OnceLock` because `vm_stop` has to clear it: a module started and
/// stopped can be started again in the same process, and a `OnceLock` would report the stale handle
/// as live.
static HANDLE: RwLock<Option<Handle>> = RwLock::new(None);

/// The host's log sink, if it installed one.
static LOG_SINK: RwLock<Option<extern "C" fn(*const c_char, usize)>> = RwLock::new(None);

/// Record `message` as this thread's last error and return `code`.
fn fail(code: c_int, message: &str) -> c_int {
    if let Ok(text) = CString::new(message) {
        LAST_ERROR.with(|slot| *slot.borrow_mut() = Some(text));
    }
    code
}

/// The `fn(&str)` the FFI crate wants, forwarding to whatever C sink the host installed.
///
/// A plain function rather than a closure because [`Engine::set_log_sink`] takes a function pointer:
/// the sink lives for the process, so capturing one in a closure would suggest a lifetime that does
/// not exist. The `static` is the capture.
fn forward_log(message: &str) {
    let sink = *LOG_SINK
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(sink) = sink {
        sink(message.as_ptr().cast(), message.len());
    }
}

/// Whether this build has a PHP engine at all.
fn linked() -> bool {
    volucer_php_ffi::LINKED
}

/// Convert `(ptr, len)` to a `&str`.
///
/// # Safety
///
/// `ptr` must be NULL, or valid for reads of `len` bytes for the duration of the caller's borrow.
unsafe fn str_at<'a>(ptr: *const c_char, len: usize, what: &str) -> Result<&'a str, String> {
    if ptr.is_null() {
        return if len == 0 {
            Ok("")
        } else {
            Err(format!("{what}: NULL pointer with length {len}"))
        };
    }
    // SAFETY: the ABI requires the host to keep the pointer valid for the whole call, and `len` to
    // describe it. A host that lies about `len` is outside the contract, exactly as it would be with
    // any C library.
    let bytes = unsafe { slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).map_err(|_| format!("{what}: not valid UTF-8"))
}

/// Convert `(ptr, len)` to optional bytes, where a NULL pointer means "absent".
///
/// # Safety
///
/// As [`str_at`].
unsafe fn bytes_opt<'a>(
    ptr: *const c_char,
    len: usize,
    what: &str,
) -> Result<Option<&'a [u8]>, String> {
    if ptr.is_null() {
        return if len == 0 {
            Ok(None)
        } else {
            Err(format!("{what}: NULL pointer with length {len}"))
        };
    }
    // SAFETY: as `str_at`.
    Ok(Some(unsafe {
        slice::from_raw_parts(ptr.cast::<u8>(), len)
    }))
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// Return the ABI version this module implements.
#[no_mangle]
pub extern "C" fn vm_abi_version() -> c_int {
    ABI_VERSION
}

/// Describe this module.
///
/// # Safety
///
/// `out` must be a valid pointer to a [`VmIdentity`], or NULL.
#[no_mangle]
pub unsafe extern "C" fn vm_identity(out: *mut VmIdentity) -> c_int {
    if out.is_null() {
        return rc::ERR_BAD_ARGUMENT;
    }

    // The strings must stay valid for the process's life, so they are built once and leaked. A
    // `OnceLock` holds the pointer, and the leak itself is what makes it stable: a `CString` that
    // were dropped would free the bytes the host still points at.
    static LANGUAGE_C: OnceLock<usize> = OnceLock::new();
    static VERSION_C: OnceLock<usize> = OnceLock::new();

    let language = *LANGUAGE_C.get_or_init(|| {
        CString::new(LANGUAGE)
            .unwrap_or_default()
            .into_raw()
            .cast::<u8>() as usize
    }) as *const c_char;

    let version = *VERSION_C.get_or_init(|| {
        CString::new(Engine::version())
            .unwrap_or_default()
            .into_raw()
            .cast::<u8>() as usize
    }) as *const c_char;

    // SAFETY: the version pointer came from a `CString` that is never freed.
    let version_len = unsafe { CStr::from_ptr(version) }.to_bytes().len();

    // SAFETY: the caller passed a non-NULL pointer, which the ABI defines as a valid `VmIdentity`.
    unsafe {
        *out = VmIdentity {
            abi_version: ABI_VERSION,
            linked: c_int::from(linked()),
            thread_safe: c_int::from(Engine::is_thread_safe()),
            module_api: Engine::module_api(),
            language,
            language_len: LANGUAGE.len(),
            version,
            version_len,
        };
    }
    rc::OK
}

/// Start PHP in this process.
///
/// # Safety
///
/// `config` must be NULL or point to a valid [`VmConfig`] whose `config` pointer stays valid for the
/// duration of the call.
#[no_mangle]
pub unsafe extern "C" fn vm_start(config: *const VmConfig) -> c_int {
    // SAFETY: forwarded unchanged; the caller's obligation is described above.
    let result = catch_unwind(AssertUnwindSafe(|| unsafe { start_inner(config) }));
    result.unwrap_or_else(|payload| fail(rc::ERR_PANIC, &panic_message(&payload)))
}

/// # Safety
///
/// As [`vm_start`].
unsafe fn start_inner(config: *const VmConfig) -> c_int {
    if RUNNING.load(Ordering::Acquire) {
        return fail(
            rc::ERR_ALREADY_STARTED,
            "a PHP engine is already running in this process",
        );
    }

    let config = if config.is_null() {
        None
    } else {
        // SAFETY: the caller passed a non-NULL pointer, which the ABI defines as valid.
        Some(unsafe { &*config })
    };

    if let Some(config) = config {
        if let Some(sink) = config.log {
            *LOG_SINK
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sink);
            // Set even when the sink differs between starts: the FFI crate ignores repeat calls and
            // `forward_log` reads the current sink on every message, so a later start's sink is the
            // one that receives them.
            Engine::set_log_sink(forward_log);
        }
        if !config.config.is_null() && config.config_len > 0 {
            // SAFETY: the caller promised this pointer is valid for the call.
            let ini = match unsafe { str_at(config.config, config.config_len, "config") } {
                Ok(ini) => ini,
                Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
            };
            if let Err(err) = Engine::set_ini_entries(ini) {
                return fail(
                    rc::ERR_START_FAILED,
                    &format!("module configuration was refused: {err}"),
                );
            }
        }
    }

    match Engine::start() {
        Ok(engine) => {
            let handle = engine.handle();
            // Attach the starting thread for the engine's life: module shutdown reads its globals,
            // and detaching here would free them before MSHUTDOWN runs. The token's `Drop` is what
            // detaches, so leaking it is what keeps the registration alive.
            match handle.attach() {
                Ok(thread) => std::mem::forget(thread),
                Err(err) => return fail(rc::ERR_START_FAILED, &err.to_string()),
            }

            ENGINE.with(|slot| *slot.borrow_mut() = Some(ManuallyDrop::new(engine)));
            *HANDLE
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
            RUNNING.store(true, Ordering::Release);
            rc::OK
        }
        Err(volucer_php_ffi::Error::AlreadyStarted) => fail(
            rc::ERR_ALREADY_STARTED,
            "a PHP engine is already running in this process",
        ),
        Err(volucer_php_ffi::Error::NoEngine) => fail(
            rc::ERR_NO_ENGINE,
            "this module was built without a PHP engine (PHP_SDK_PATH was unset)",
        ),
        Err(err) => fail(rc::ERR_START_FAILED, &err.to_string()),
    }
}

/// Stop PHP.
#[no_mangle]
pub extern "C" fn vm_stop() -> c_int {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // Clear the lane-visible handle first: a lane that calls `vm_execute` during shutdown must
        // see "not started" rather than a handle whose engine is being torn down.
        RUNNING.store(false, Ordering::Release);
        *HANDLE
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;

        let Some(engine) = ENGINE.with(|slot| slot.borrow_mut().take()) else {
            // Never started, or already stopped. The ABI says both are fine.
            return rc::OK;
        };
        // SAFETY: the `ManuallyDrop` wrapper exists precisely so this is the only place the value is
        // dropped, and `take` above guarantees it happens once. `Engine::stop` is the documented
        // shutdown for the thread that started it, which is the ABI's requirement for this call.
        ManuallyDrop::into_inner(engine).stop();
        rc::OK
    }));
    result.unwrap_or_else(|payload| fail(rc::ERR_PANIC, &panic_message(&payload)))
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

/// Register the calling thread with the engine.
#[no_mangle]
pub extern "C" fn vm_thread_attach() -> c_int {
    let result = catch_unwind(AssertUnwindSafe(|| {
        if !linked() {
            return fail(rc::ERR_NO_ENGINE, "this module has no PHP engine linked");
        }
        let handle = *HANDLE
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(handle) = handle else {
            return fail(rc::ERR_NOT_STARTED, "no PHP engine is running");
        };
        match handle.attach() {
            Ok(thread) => {
                // Leaked so the registration outlives this call; `vm_thread_detach` releases it.
                std::mem::forget(thread);
                rc::OK
            }
            Err(err) => fail(rc::ERR_START_FAILED, &err.to_string()),
        }
    }));
    result.unwrap_or_else(|payload| fail(rc::ERR_PANIC, &panic_message(&payload)))
}

/// Release the calling thread's PHP state.
#[no_mangle]
pub extern "C" fn vm_thread_detach() {
    // No `catch_unwind` guard: the shim's detach is `zend_try`-wrapped internally and cannot unwind,
    // and swallowing a panic here would leave the thread registered while reporting success.
    detach_current_thread();
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// Run one script and fill `out` with its response.
///
/// # Safety
///
/// `request` must point to a valid [`VmRequest`] whose pointers stay valid for the call, and `out`
/// must point to a writable [`VmResponse`]. Both must be non-NULL.
#[no_mangle]
pub unsafe extern "C" fn vm_execute(request: *const VmRequest, out: *mut VmResponse) -> c_int {
    // SAFETY: forwarded unchanged; the caller's obligation is described above.
    unsafe { execute_entry(request, out, false, None) }
}

/// Run one script with the request body pulled through `body` in chunks.
///
/// Same contract as [`vm_execute`], plus a `VM_OUTCOME_BODY_ERROR` outcome (status 413/408/502)
/// when the body source fails. Advertised by `VM_CAP_STREAM_REQUEST_BODY`.
///
/// # Safety
///
/// `request` and `body` must be valid for the call, and `out` must be writable and non-NULL.
#[no_mangle]
pub unsafe extern "C" fn vm_execute_streaming(
    request: *const VmRequest,
    body: *const VmBodySource,
    out: *mut VmResponse,
) -> c_int {
    // SAFETY: forwarded unchanged; the caller's obligation is described above.
    unsafe { execute_entry(request, out, false, Some(body)) }
}

/// Run one script and fill `out` with its response, **leaving the PHP request open**.
///
/// The host renders and sends the answer while the interpreter's request is still live, then calls
/// `vm_request_finish` on the same thread. Destructors, shutdown functions, `RSHUTDOWN` and the INI
/// restore therefore run concurrent with the front-end's write rather than in front of it.
///
/// # Safety
///
/// As [`vm_execute`]. Every `VM_OK` return must be paired with exactly one `vm_request_finish` on
/// the same thread before the next `vm_execute`/`vm_execute_deferred` on it; a `VM_ERR_*` return
/// leaves no request open.
#[no_mangle]
pub unsafe extern "C" fn vm_execute_deferred(
    request: *const VmRequest,
    out: *mut VmResponse,
) -> c_int {
    // SAFETY: forwarded unchanged; the caller's obligation is described above.
    unsafe { execute_entry(request, out, true, None) }
}

/// Tears down the request left open by `vm_execute_deferred` on this thread.
///
/// Returns 1 when a request was active and has been shut down, 0 when there was none. Safe to call
/// twice, and safe on a thread that never ran a deferred request.
#[no_mangle]
pub extern "C" fn vm_request_finish() -> c_int {
    let result = catch_unwind(AssertUnwindSafe(|| c_int::from(finish_request())));
    result.unwrap_or_else(|payload| fail(rc::ERR_PANIC, &panic_message(&payload)))
}

/// The shared body of [`vm_execute`] and [`vm_execute_deferred`].
///
/// # Safety
///
/// As [`vm_execute`].
unsafe fn execute_entry(
    request: *const VmRequest,
    out: *mut VmResponse,
    deferred: bool,
    streaming: Option<*const VmBodySource>,
) -> c_int {
    if out.is_null() {
        return fail(rc::ERR_BAD_ARGUMENT, "vm_execute: `out` was NULL");
    }
    // SAFETY: the caller passed a non-NULL pointer, and the ABI makes it writable.
    unsafe { ptr::write(out, zeroed_response()) };

    // SAFETY: `out` is non-NULL and was just zeroed; `request` is validated inside.
    let result = catch_unwind(AssertUnwindSafe(|| unsafe {
        execute_inner(request, out, deferred, streaming)
    }));
    result.unwrap_or_else(|payload| {
        // SAFETY: `out` is valid and holds only module-owned state, which `vm_response_free` can
        // release. Doing it here keeps a panic from leaking what a partial fill allocated.
        if deferred || streaming.is_some() {
            // A panic mid-request would otherwise leave the request open on a thread the host is
            // about to reuse; closing it here is the same recovery `vphp_request_begin` performs.
            let _ = finish_request();
        }
        unsafe { vm_response_free(out) };
        fail(rc::ERR_PANIC, &panic_message(&payload))
    })
}

/// Release a response's allocations and zero the struct.
///
/// # Safety
///
/// `response` must be NULL, or point to a struct [`vm_execute`] filled in that has not already been
/// freed.
#[no_mangle]
pub unsafe extern "C" fn vm_response_free(response: *mut VmResponse) {
    if response.is_null() {
        return;
    }
    // SAFETY: the caller passed a non-NULL pointer the ABI defines as a `vm_response` it owns.
    let response = unsafe { &mut *response };
    if !response.owner.is_null() {
        // SAFETY: `owner` came from `Box::into_raw` in `fill`, and this is the only place that
        // reconstitutes it. The pointer is zeroed immediately afterwards, so a second call is a
        // no-op rather than a double free.
        drop(unsafe { Box::from_raw(response.owner) });
        response.owner = ptr::null_mut();
    }
    // SAFETY: same pointer, still valid.
    unsafe { ptr::write(response, zeroed_response()) };
}

/// Why the last failing call on this thread failed. Never NULL.
#[no_mangle]
pub extern "C" fn vm_last_error() -> *const c_char {
    // A static empty string keeps the "never NULL" promise without an `Option` for the caller to
    // check. The shim's own message is process-wide, so it is not consulted: this ABI reports the
    // message for the call *this thread* made.
    static EMPTY: [u8; 1] = [0];
    LAST_ERROR.with(|slot| match slot.borrow().as_ref() {
        Some(message) => message.as_ptr(),
        None => EMPTY.as_ptr().cast(),
    })
}

/// Which optional entry points this build exports. Mirrors `VM_CAP_*`.
///
/// Deliberately a separate call rather than a field in [`VmIdentity`]: a host resolves it lazily, so
/// a module built before an optional entry point existed keeps loading, and the ABI version stays
/// where it is.
#[no_mangle]
pub extern "C" fn vm_capabilities() -> std::ffi::c_uint {
    let mut bits = cap::DEFERRED_FINISH;
    if linked() {
        bits |= cap::STREAM_REQUEST_BODY | cap::STREAM_RESPONSE;
    }
    if worker_supported() {
        bits |= cap::WORKER | cap::WEBSOCKET_EVENT;
    }
    bits
}

/// Adopt an engine inherited through `fork()` in a prefork worker.
///
/// The module exports this optional entry point; the host calls it once in the child before the
/// first attach. It returns `VM_OK`, or the module's last error when no engine is running, this is
/// the parent, or the engine is thread-safe.
#[no_mangle]
pub extern "C" fn vm_adopt_after_fork() -> c_int {
    let result = catch_unwind(AssertUnwindSafe(
        || match volucer_php_ffi::adopt_after_fork_raw() {
            Ok(()) => rc::OK,
            Err(volucer_php_ffi::Error::NoEngine) => fail(
                rc::ERR_NO_ENGINE,
                "this process has no running PHP engine to adopt",
            ),
            Err(err) => fail(rc::ERR_START_FAILED, &err.to_string()),
        },
    ));
    result.unwrap_or_else(|payload| fail(rc::ERR_PANIC, &panic_message(&payload)))
}

/// Boot `entrypoint` once inside a resident PHP request and serve requests on this thread.
///
/// # Safety
///
/// `entrypoint` must be a NUL-terminated path, and `ops` must point to a table whose `context`
/// outlives this call and whose callbacks obey the header's rules (no unwinding, no re-entry).
#[no_mangle]
pub unsafe extern "C" fn vm_worker_run(
    entrypoint: *const c_char,
    ops: *const VmWorkerOps,
) -> c_int {
    let result = catch_unwind(AssertUnwindSafe(|| unsafe {
        worker_run_inner(entrypoint, ops)
    }));
    result.unwrap_or_else(|payload| fail(rc::ERR_PANIC, &panic_message(&payload)))
}

/// # Safety
///
/// As [`vm_worker_run`].
unsafe fn worker_run_inner(entrypoint: *const c_char, ops: *const VmWorkerOps) -> c_int {
    if !linked() {
        return fail(rc::ERR_NO_ENGINE, "this module has no PHP engine linked");
    }
    if !RUNNING.load(Ordering::Acquire) {
        return fail(rc::ERR_NOT_STARTED, "no PHP engine is running");
    }
    if entrypoint.is_null() || ops.is_null() {
        return fail(
            rc::ERR_BAD_ARGUMENT,
            "vm_worker_run: `entrypoint` and `ops` are both required",
        );
    }

    // SAFETY: the caller promised both pointers are valid for the call.
    let path = unsafe { CStr::from_ptr(entrypoint) }
        .to_string_lossy()
        .into_owned();
    if path.is_empty() {
        return fail(
            rc::ERR_BAD_ARGUMENT,
            "vm_worker_run: `entrypoint` was empty",
        );
    }
    // SAFETY: as above.
    let ops = unsafe { &*ops };

    // **The host's pointers reach the shim unchanged.** Its ABI already promises that every string a
    // `take_request` publishes outlives the matching `send_response`, which is exactly what the shim
    // needs, so converting through `WorkerRequest` here was copying each field and each header twice
    // per request for nothing.
    let table = volucer_php_ffi::RawWorkerTable {
        take_request: ops.take_request,
        send_response: ops.send_response,
        context: ops.context,
        read_body: ops.read_body,
        open_response: ops.open_response,
        write_response_chunk: ops.write_response_chunk,
        end_response: ops.end_response,
    };

    // SAFETY: the host's callbacks obey the header's contract (no unwinding, pointers live until
    // `send_response` returns), and `table` outlives the call.
    match unsafe { run_worker_raw(&path, &table) } {
        Ok(outcome) => outcome_code(outcome),
        Err(volucer_php_ffi::Error::NoEngine) => {
            fail(rc::ERR_NO_ENGINE, "this module has no PHP engine linked")
        }
        Err(volucer_php_ffi::Error::NotAttached) => fail(
            rc::ERR_NOT_ATTACHED,
            "this thread is not attached to the PHP engine",
        ),
        Err(volucer_php_ffi::Error::Startup(reason)) => fail(rc::ERR_START_FAILED, &reason),
        Err(err) => fail(rc::ERR_START_FAILED, &err.to_string()),
    }
}

/// An [`Outcome`] as the `VM_OUTCOME_*` the header declares.
fn outcome_code(outcome: Outcome) -> c_int {
    match outcome {
        Outcome::Ok => rc::OUTCOME_OK,
        Outcome::Exit => rc::OUTCOME_EXIT,
        Outcome::Bailout => rc::OUTCOME_BAILOUT,
        Outcome::Timeout => rc::OUTCOME_TIMEOUT,
        Outcome::BodyError => rc::OUTCOME_BODY_ERROR,
    }
}

fn zeroed_response() -> VmResponse {
    VmResponse {
        outcome: rc::OUTCOME_OK,
        status: 0,
        body: ptr::null(),
        body_len: 0,
        headers: ptr::null_mut(),
        header_count: 0,
        log: ptr::null(),
        log_len: 0,
        had_fatal: 0,
        owner: ptr::null_mut(),
    }
}

/// The body of [`vm_execute`], after the `out` check.
///
/// # Safety
///
/// `request` must be valid or NULL, and `out` must be a valid, zeroed [`VmResponse`].
unsafe fn execute_inner(
    request: *const VmRequest,
    out: *mut VmResponse,
    deferred: bool,
    streaming: Option<*const VmBodySource>,
) -> c_int {
    if request.is_null() {
        return fail(rc::ERR_BAD_ARGUMENT, "vm_execute: `request` was NULL");
    }
    let streaming = match streaming {
        None => None,
        Some(source) if source.is_null() => {
            return fail(
                rc::ERR_BAD_ARGUMENT,
                "vm_execute_streaming: `body` was NULL",
            )
        }
        Some(source) => {
            // SAFETY: the caller promised the source is valid for the call.
            let source = unsafe { &*source };
            if source.read_body.is_none() {
                return fail(
                    rc::ERR_BAD_ARGUMENT,
                    "vm_execute_streaming: `body.read_body` was NULL",
                );
            }
            Some(source)
        }
    };
    // `linked` before `RUNNING`, because the two failures mean different things and a stub module can
    // never satisfy the second: reporting "not started" would tell an operator to call `vm_start`
    // when the real problem is that this build has no PHP engine at all.
    if !linked() {
        return fail(rc::ERR_NO_ENGINE, "this module has no PHP engine linked");
    }
    if !RUNNING.load(Ordering::Acquire) {
        return fail(rc::ERR_NOT_STARTED, "no PHP engine is running");
    }

    // SAFETY: non-NULL, and the ABI defines it as a valid `VmRequest`.
    let raw = unsafe { &*request };

    // SAFETY: every `str_at`/`bytes_opt` below borrows a pointer the caller promised is valid for
    // this call.
    let method = match unsafe { str_at(raw.method, raw.method_len, "method") } {
        Ok(value) => value,
        Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
    };
    let uri = match unsafe { str_at(raw.uri, raw.uri_len, "uri") } {
        Ok(value) => value,
        Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
    };
    let query = match unsafe { str_at(raw.query, raw.query_len, "query") } {
        Ok(value) => value,
        Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
    };
    let script = match unsafe { str_at(raw.script, raw.script_len, "script") } {
        Ok(value) => value,
        Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
    };
    if script.is_empty() {
        return fail(rc::ERR_BAD_ARGUMENT, "vm_execute: `script` was empty");
    }

    // NULL `content_type` means "no body to parse", which the ABI keeps distinct from an empty
    // string because PHP treats the two differently.
    let content_type = if raw.content_type.is_null() {
        None
    } else {
        // SAFETY: as above.
        match unsafe { str_at(raw.content_type, raw.content_type_len, "content_type") } {
            Ok(value) => Some(value),
            Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
        }
    };

    // SAFETY: as above.
    let cookie = match unsafe { str_at(raw.cookie, raw.cookie_len, "cookie") } {
        Ok("") => None,
        Ok(value) => Some(value),
        Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
    };

    // SAFETY: as above.
    let body = if streaming.is_some() {
        &[][..]
    } else {
        match unsafe { bytes_opt(raw.body, raw.body_len, "body") } {
            Ok(Some(body)) => body,
            Ok(None) => &[],
            Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
        }
    };

    let server = if raw.server.is_null() {
        if raw.server_count != 0 {
            return fail(
                rc::ERR_BAD_ARGUMENT,
                "vm_execute: `server` was NULL with a non-zero count",
            );
        }
        Vec::new()
    } else if raw.server_count == 0 {
        Vec::new()
    } else {
        // SAFETY: the host promised `server_count` valid pairs.
        let pairs = unsafe { slice::from_raw_parts(raw.server, raw.server_count) };
        let mut converted = Vec::with_capacity(pairs.len());
        for pair in pairs {
            // SAFETY: as above, per pair.
            let name = match unsafe { str_at(pair.name, pair.name_len, "server name") } {
                Ok(value) => value,
                Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
            };
            // SAFETY: as above.
            let value = match unsafe { str_at(pair.value, pair.value_len, "server value") } {
                Ok(value) => value,
                Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
            };
            converted.push((name, value));
        }
        converted
    };

    let request = Request {
        method,
        uri,
        query_string: query,
        content_type,
        cookie,
        body,
        server,
        // `<= 0` is PHP's own "no limit", so it maps to `None` rather than to a zero-second budget
        // that would fire immediately.
        timeout: (raw.timeout_seconds > 0).then_some(raw.timeout_seconds as u64),
    };

    // The thread attached in `vm_thread_attach`; `execute_attached*` reports `NotAttached` if it
    // did not, which is why no separate check is needed here.
    let executed = if let Some(source) = streaming {
        execute_attached_streaming(script, &request, raw.content_length, source)
    } else if deferred {
        execute_attached_deferred(script, &request)
    } else {
        execute_attached(script, &request)
    };
    match executed {
        Ok(response) => {
            // SAFETY: non-NULL and zeroed, as `vm_execute` documents.
            unsafe { fill(out, response) };
            rc::OK
        }
        Err(volucer_php_ffi::Error::RequestStartup) => fail(
            rc::ERR_REQUEST_STARTUP,
            "php_request_startup() failed: the body could not be parsed or a module's RINIT bailed \
             out",
        ),
        Err(volucer_php_ffi::Error::NoEngine) => {
            fail(rc::ERR_NO_ENGINE, "this module has no PHP engine linked")
        }
        Err(volucer_php_ffi::Error::NotAttached) => fail(
            rc::ERR_NOT_ATTACHED,
            "this thread is not attached to the PHP engine",
        ),
        Err(err) => fail(rc::ERR_START_FAILED, &err.to_string()),
    }
}

/// Move a [`Response`] into the host's struct, transferring ownership of every buffer to `owner`.
///
/// # Safety
///
/// `out` must be a valid, zeroed [`VmResponse`].
unsafe fn fill(out: *mut VmResponse, response: Response) {
    let body_len = response.body.len();
    let status = c_int::from(response.status);
    let had_fatal = c_int::from(response.had_fatal);

    // Built in dependency order: the strings first, then the array that points at them, then the
    // owner that holds both. Nothing may move after the last pointer is taken, which is why the
    // owner is boxed before any pointer into it is read.
    let header_storage: Vec<(CString, CString)> = response
        .headers
        .into_iter()
        // A header name or value containing a NUL cannot be expressed as a `CString` and could not
        // have been a real HTTP header either. Dropping it is the narrow answer: the alternative is
        // failing a whole request over a header the client could never have received.
        .filter_map(|(name, value)| {
            let name = CString::new(name).ok()?;
            let value = CString::new(value).ok()?;
            Some((name, value))
        })
        .collect();
    let headers: Vec<VmHeader> = header_storage
        .iter()
        .map(|(name, value)| VmHeader {
            name: name.as_ptr(),
            name_len: name.as_bytes().len(),
            value: value.as_ptr(),
            value_len: value.as_bytes().len(),
        })
        .collect();

    let owned = Box::new(VmOwned {
        body: response.body,
        log: response.log.into_bytes(),
        header_storage,
        headers,
    });

    let owner = Box::into_raw(owned);
    // SAFETY: `owner` came from a live `Box`, and nothing frees it before `vm_response_free`
    // reconstitutes it. Reading through it here — rather than through the moved `Box` — is what
    // keeps the pointers valid: a boxed allocation does not move.
    let owned = unsafe { &*owner };

    let body = if owned.body.is_empty() {
        ptr::null()
    } else {
        owned.body.as_ptr().cast()
    };
    let log = if owned.log.is_empty() {
        ptr::null()
    } else {
        owned.log.as_ptr().cast()
    };
    let log_len = owned.log.len();
    let headers_ptr = owned.headers.as_ptr().cast_mut();
    let header_count = owned.header_count();

    let outcome = outcome_code(response.outcome);

    // SAFETY: `out` is valid and zeroed.
    unsafe {
        *out = VmResponse {
            outcome,
            status,
            body,
            body_len,
            headers: headers_ptr,
            header_count,
            log,
            log_len,
            had_fatal,
            owner,
        };
    }
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        format!("the plugin panicked: {message}")
    } else if let Some(message) = payload.downcast_ref::<String>() {
        format!("the plugin panicked: {message}")
    } else {
        "the plugin panicked".to_string()
    }
}
