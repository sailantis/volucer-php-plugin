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
    detach_current_thread, execute_attached, run_worker, worker_supported, Engine, Handle, Outcome,
    Request, Response, WorkerOps, WorkerRequest, WorkerResponse,
};

/// The ABI this module implements. Mirrors `VM_ABI_VERSION` in the header.
pub const ABI_VERSION: c_int = 1;

/// The `VM_CAP_*` bits. Mirrors the header.
pub mod cap {
    /// `vm_worker_run` is exported and this engine can keep one request alive across many.
    pub const WORKER: u32 = 1;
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
}

/// One response header, as the header defines it.
#[repr(C)]
pub struct VmHeader {
    pub name: *const c_char,
    pub name_len: usize,
    pub value: *const c_char,
    pub value_len: usize,
}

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
    pub ini: *const c_char,
    pub ini_len: usize,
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
pub use volucer_php_ffi::WorkerPair;

/// The C request the host fills, declared here because it is this module's own boundary type.
///
/// Deliberately a separate declaration from the FFI crate's `WorkerRequest`: that one is the *owned* form
/// a Rust host returns from `take_request`, while this is the raw pointer form that crosses the C ABI.
/// The conversion happens once, in [`into_worker_request`].
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VmWorkerRequest {
    method: *const c_char,
    method_len: usize,
    uri: *const c_char,
    uri_len: usize,
    path: *const c_char,
    path_len: usize,
    query: *const c_char,
    query_len: usize,
    content_type: *const c_char,
    content_type_len: usize,
    cookie: *const c_char,
    cookie_len: usize,
    body: *const c_char,
    body_len: usize,
    server: *const WorkerPair,
    server_count: usize,
    headers: *const WorkerPair,
    header_count: usize,
}

/// One response a resident worker lane produced, mirroring `vm_worker_response`.
///
/// The host fills this and the module reads it during the callback, so every pointer only has to live for
/// that call.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VmWorkerResponse {
    /// The HTTP status. Zero or negative means the script set none and the host chooses.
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

/// The callbacks a host publishes for one lane.
#[repr(C)]
pub struct VmWorkerOps {
    /// Block for the next request. `1` and a filled `out`, `0` to end the lane, `< 0` on failure.
    pub take_request: Option<unsafe extern "C" fn(*mut VmWorkerRequest, *mut c_void) -> c_int>,
    /// Deliver one response.
    pub send_response: Option<unsafe extern "C" fn(*const VmWorkerResponse, *mut c_void)>,
    /// Passed back to both unchanged.
    pub context: *mut c_void,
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
/// `config` must be NULL or point to a valid [`VmConfig`] whose `ini` pointer stays valid for the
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
        if !config.ini.is_null() && config.ini_len > 0 {
            // SAFETY: the caller promised this pointer is valid for the call.
            let ini = match unsafe { str_at(config.ini, config.ini_len, "config.ini") } {
                Ok(ini) => ini,
                Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
            };
            if let Err(err) = Engine::set_ini_entries(ini) {
                return fail(
                    rc::ERR_START_FAILED,
                    &format!("php.ini entries were refused: {err}"),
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
    if out.is_null() {
        return fail(rc::ERR_BAD_ARGUMENT, "vm_execute: `out` was NULL");
    }
    // SAFETY: the caller passed a non-NULL pointer, and the ABI makes it writable.
    unsafe { ptr::write(out, zeroed_response()) };

    // SAFETY: `out` is non-NULL and was just zeroed; `request` is validated inside.
    let result = catch_unwind(AssertUnwindSafe(|| unsafe { execute_inner(request, out) }));
    result.unwrap_or_else(|payload| {
        // SAFETY: `out` is valid and holds only module-owned state, which `vm_response_free` can
        // release. Doing it here keeps a panic from leaking what a partial fill allocated.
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
    if worker_supported() {
        cap::WORKER
    } else {
        0
    }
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

    // The C ops table is a per-lane value that has to be reachable from the callbacks. It is boxed
    // so its address is stable, and the box is dropped only after `run_worker` returns — that is
    // what makes the `context` pointer sound for the whole call.
    let bridge = Box::new(WorkerBridge {
        take_request: ops.take_request,
        send_response: ops.send_response,
        context: ops.context,
    });

    match run_worker(&path, bridge.as_ref()) {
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

/// The host's two callbacks, adapted from the C table to [`WorkerOps`].
///
/// This exists because [`volucer_php_ffi::run_worker`] takes a Rust trait, while the module's own
/// boundary is a C table. Both directions end up as trampolines, and keeping them here means the
/// Rust-facing side never has to know about `void *`.
struct WorkerBridge {
    take_request: Option<unsafe extern "C" fn(*mut VmWorkerRequest, *mut c_void) -> c_int>,
    send_response: Option<unsafe extern "C" fn(*const VmWorkerResponse, *mut c_void)>,
    context: *mut c_void,
}

// SAFETY: the C callbacks are the host's, and the host guarantees they may be called from the lane
// thread that runs this worker. `context` is a `void *` the host owns; moving the bridge between
// threads does not move what it points at.
unsafe impl Send for WorkerBridge {}
unsafe impl Sync for WorkerBridge {}

impl WorkerOps for WorkerBridge {
    fn take_request(&self) -> Option<WorkerRequest> {
        let take = self.take_request?;
        let mut raw = std::mem::MaybeUninit::<VmWorkerRequest>::zeroed();
        // SAFETY: the table was validated non-NULL by the caller, `raw` is writable, and the host's
        // contract is that it fills `raw` and returns 1/0/negative.
        let taken = unsafe { take(raw.as_mut_ptr(), self.context) };
        match taken {
            1 => {
                // SAFETY: the host said it filled the struct.
                let raw = unsafe { raw.assume_init() };
                // SAFETY: every pointer was published by the host for this iteration, which the ABI
                // requires to outlive `send_response`.
                Some(unsafe { into_worker_request(&raw) })
            }
            // `0` is a graceful stop, and a negative value is a host failure. Both end the lane —
            // the difference is reported by the shim, which records the reason — because there is
            // no request to hand a script either way.
            _ => None,
        }
    }

    fn send_response(&self, response: &WorkerResponse) {
        let Some(send) = self.send_response else {
            return;
        };
        // The C form is the same `#[repr(C)]` layout the FFI crate's `WorkerResponse` describes, so
        // the pointers are reinterpreted rather than the headers rebuilt: both sides are views of one
        // struct, and a rebuild would allocate once per response to no purpose.
        let raw = VmWorkerResponse {
            status: response.status,
            headers: response.headers.cast(),
            header_count: response.header_count,
            body: response.body,
            body_len: response.body_len,
        };
        // SAFETY: `raw` points into `response`, which is alive for this whole callback.
        unsafe { send(&raw, self.context) };
    }
}

/// Read a host-filled C request into the owned form the FFI crate's trampolines hand to PHP.
///
/// # Safety
///
/// Every pointer in `raw` must be valid for the iteration it belongs to.
unsafe fn into_worker_request(raw: &VmWorkerRequest) -> WorkerRequest {
    // SAFETY: each pointer is valid for its stated length, per the caller's promise.
    let text = |ptr: *const c_char, len: usize| -> &str {
        if ptr.is_null() || len == 0 {
            return "";
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        std::str::from_utf8(bytes).unwrap_or("")
    };
    // SAFETY: as above; the pair arrays are valid for their counts.
    let pairs = |ptr: *const WorkerPair, count: usize| -> Vec<(String, String)> {
        if ptr.is_null() || count == 0 {
            return Vec::new();
        }
        unsafe { std::slice::from_raw_parts(ptr, count) }
            .iter()
            .map(|pair| {
                let (name, value) = unsafe { pair.as_strs() };
                (name.to_string(), value.to_string())
            })
            .collect()
    };

    let mut builder = WorkerRequest::builder()
        .method(text(raw.method, raw.method_len))
        .uri(text(raw.uri, raw.uri_len))
        .path(text(raw.path, raw.path_len))
        .query(text(raw.query, raw.query_len))
        .body(unsafe {
            if raw.body.is_null() || raw.body_len == 0 {
                &[]
            } else {
                std::slice::from_raw_parts(raw.body.cast::<u8>(), raw.body_len)
            }
        });
    if !raw.content_type.is_null() {
        builder = builder.content_type(text(raw.content_type, raw.content_type_len));
    }
    if !raw.cookie.is_null() {
        builder = builder.cookie(text(raw.cookie, raw.cookie_len));
    }
    let mut request = builder.build();
    // Assigned rather than added one at a time through the builder, because the C ABI layer reads two whole
    // pair arrays off a struct.
    request.set_pairs(
        pairs(raw.server, raw.server_count),
        pairs(raw.headers, raw.header_count),
    );
    request
}

/// An [`Outcome`] as the `VM_OUTCOME_*` the header declares.
fn outcome_code(outcome: Outcome) -> c_int {
    match outcome {
        Outcome::Ok => rc::OUTCOME_OK,
        Outcome::Exit => rc::OUTCOME_EXIT,
        Outcome::Bailout => rc::OUTCOME_BAILOUT,
        Outcome::Timeout => rc::OUTCOME_TIMEOUT,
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
unsafe fn execute_inner(request: *const VmRequest, out: *mut VmResponse) -> c_int {
    if request.is_null() {
        return fail(rc::ERR_BAD_ARGUMENT, "vm_execute: `request` was NULL");
    }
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
    let body = match unsafe { bytes_opt(raw.body, raw.body_len, "body") } {
        Ok(Some(body)) => body,
        Ok(None) => &[],
        Err(message) => return fail(rc::ERR_BAD_ARGUMENT, &message),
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

    // The thread attached in `vm_thread_attach`; `execute_attached` reports `NotAttached` if it did
    // not, which is why no separate check is needed here.
    match execute_attached(script, &request) {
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

    let outcome = match response.outcome {
        Outcome::Ok => rc::OUTCOME_OK,
        Outcome::Exit => rc::OUTCOME_EXIT,
        Outcome::Bailout => rc::OUTCOME_BAILOUT,
        Outcome::Timeout => rc::OUTCOME_TIMEOUT,
    };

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
