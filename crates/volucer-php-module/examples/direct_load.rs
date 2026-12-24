//! Phase 0: load `volucer_php` as a shared object and call PHP through it.
//!
//! This is the direct-load proof. It does what a host does — `dlopen` a module, check its ABI, start
//! one engine, attach a thread, run a request — and nothing else. There is no socket, no protocol and
//! no host process, so a request here costs one function call, which is the whole point of the
//! module over an isolated host.
//!
//! # What it proves, in order
//!
//! 1. The module loads and reports its ABI version.
//! 2. It reports who it is, including whether a PHP engine is actually linked. A stub module says
//!    `linked = false` here rather than failing later in a confusing place.
//! 3. One engine starts, and this thread attaches.
//! 4. A script runs and its response comes back — status, headers, body.
//! 5. **A real extension loads**, both through `extension=` at startup and through `dl()` at run
//!    time. This is the check that decides whether the shared-object design works at all: a PHP
//!    extension resolves its Zend symbols from the engine, so the module must link a *shared* engine
//!    rather than embed a static one.
//!
//!    The loading *flag* is a narrower question, and this example can show both sides of it. Set
//!    `VOLUCER_PHP_RTLD=local` to load with `RTLD_LOCAL` instead of `RTLD_GLOBAL`: an extension
//!    loaded through PHP still works (PHP's own `dlopen` runs inside the engine's scope), whereas one
//!    opened by a host from the main program's scope does not. See the note on `load_globally`.
//!
//! # Running it
//!
//! ```sh
//! PHP_SDK_PATH=$HOME/php-sdk-shared cargo build -p volucer-php-module
//! VOLUCER_TEST_EXTENSION_DIR=/path/to/ext \
//!   cargo run -p volucer-php-module --example direct_load
//! ```
//!
//! Set `VOLUCER_PHP_MODULE` when the built shared object is not beside this example's binary.
//! Set `VOLUCER_PHP_DIR` to keep the scripts it writes instead of using a temporary directory.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_long};
use std::path::{Path, PathBuf};
use std::ptr;

use libloading::Library;

// --- the module's ABI, restated ------------------------------------------------
//
// Restated rather than imported on purpose: a real host includes the header, and repeating the
// layout here is what makes a drift between this example and `shim/volucer_php_module.h` a compile
// error in this file rather than memory corruption at run time.

const VM_ABI_VERSION: c_int = 1;

const VM_OK: c_int = 0;
const VM_OUTCOME_OK: c_int = 0;

#[repr(C)]
#[derive(Default)]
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

// --- the module's entry points -------------------------------------------------

type AbiVersion = unsafe extern "C" fn() -> c_int;
type Identity = unsafe extern "C" fn(*mut VmIdentity) -> c_int;
type Start = unsafe extern "C" fn(*const VmConfig) -> c_int;
type Stop = unsafe extern "C" fn() -> c_int;
type ThreadAttach = unsafe extern "C" fn() -> c_int;
type ThreadDetach = unsafe extern "C" fn();
type Execute = unsafe extern "C" fn(*const VmRequest, *mut VmResponse) -> c_int;
type ResponseFree = unsafe extern "C" fn(*mut VmResponse);
type LastError = unsafe extern "C" fn() -> *const c_char;

/// The module, loaded and resolved.
struct Module {
    version: AbiVersion,
    identity: Identity,
    start: Start,
    stop: Stop,
    thread_attach: ThreadAttach,
    thread_detach: ThreadDetach,
    execute: Execute,
    response_free: ResponseFree,
    last_error: LastError,
    /// Held last and never read: dropping it unloads the module, and every symbol above points into
    /// it. Field order is the guarantee that the symbols die before the library does.
    _library: Library,
}

impl Module {
    /// `dlopen` the module and resolve the ABI.
    ///
    /// # Safety
    ///
    /// The module must be a `volucer_php` build for this ABI. Nothing can verify that beyond the
    /// version number it reports, which is exactly why [`Module::load`] checks it before returning.
    unsafe fn load(path: &Path) -> Result<Self, String> {
        let library = unsafe { load_globally(path) }?;

        // A small macro rather than nine copies of the same `get`/`transmute`: each symbol is
        // resolved by its exact name and transmuted to the signature the header declares.
        macro_rules! resolve {
            ($name:literal, $ty:ty) => {
                *library
                    .get::<$ty>(concat!($name, "\0").as_bytes())
                    .map_err(|e| format!("{}: {e}", $name))?
            };
        }

        // SAFETY: as documented on the function.
        let module = unsafe {
            Module {
                version: resolve!("vm_abi_version", AbiVersion),
                identity: resolve!("vm_identity", Identity),
                start: resolve!("vm_start", Start),
                stop: resolve!("vm_stop", Stop),
                thread_attach: resolve!("vm_thread_attach", ThreadAttach),
                thread_detach: resolve!("vm_thread_detach", ThreadDetach),
                execute: resolve!("vm_execute", Execute),
                response_free: resolve!("vm_response_free", ResponseFree),
                last_error: resolve!("vm_last_error", LastError),
                _library: library,
            }
        };
        Ok(module)
    }

    /// The module's own explanation for its last failure.
    fn error(&self) -> String {
        // SAFETY: the ABI documents this as never NULL and valid until the next failing call on this
        // thread.
        unsafe { CStr::from_ptr((self.last_error)()) }
            .to_string_lossy()
            .into_owned()
    }
}

/// `dlopen` with global symbol visibility, which is what a PHP extension needs.
///
/// # Safety
///
/// The returned `Library` owns the handle; the caller must keep it alive as long as any resolved
/// symbol is used.
///
/// # Measured: what `RTLD_GLOBAL` actually buys
///
/// The header says "load with global visibility or extensions fail". That is true of the *loader
/// path*, and the exact mechanism is narrower than the summary, so it is recorded here rather than
/// left as folklore.
///
/// An extension loaded **through PHP** (`extension=` at startup, or `dl()` at run time) resolves
/// against the engine, because the engine is a `NEEDED` dependency of this module and PHP's own
/// `dlopen` runs from inside the engine's scope. Measured: with `VOLUCER_PHP_RTLD=local`, a real
/// extension still loaded and reported `loaded`.
///
/// An extension loaded **by the host, from the main program's scope**, is the case that fails.
/// Measured directly with a C loader that opened this module and then `dlopen`ed the extension:
///
/// | Module loaded as | Extension opened from the main scope |
/// |---|---|
/// | `RTLD_LOCAL` | `undefined symbol: zend_wrong_parameters_count_error` |
/// | `RTLD_GLOBAL` | loads |
///
/// So `RTLD_GLOBAL` is required for the case a host can plausibly hit — preloading, a shared
/// extension cache, or any extension opened outside PHP — and it is the default here for that
/// reason. `VOLUCER_PHP_RTLD=local` exists so the difference can be reproduced rather than believed.
#[cfg(unix)]
unsafe fn load_globally(path: &Path) -> Result<Library, String> {
    use libloading::os::unix::{Library as OsLibrary, RTLD_GLOBAL, RTLD_LOCAL, RTLD_NOW};

    // `Library::new` is `RTLD_NOW | RTLD_LOCAL`, which is precisely the mode that leaves an
    // extension loaded outside PHP unable to resolve Zend symbols — so the flags are stated rather
    // than defaulted.
    let global = !matches!(
        std::env::var("VOLUCER_PHP_RTLD").as_deref(),
        Ok("local") | Ok("LOCAL")
    );
    let flags = if global {
        RTLD_NOW | RTLD_GLOBAL
    } else {
        RTLD_NOW | RTLD_LOCAL
    };
    println!(
        "load:    {}",
        if global { "RTLD_GLOBAL" } else { "RTLD_LOCAL" }
    );

    let library = unsafe { OsLibrary::open(Some(path), flags) }
        .map_err(|e| format!("dlopen({}): {e}", path.display()))?;
    Ok(library.into())
}

/// `LoadLibrary` on Windows.
///
/// # Safety
///
/// As the Unix arm, but **with the module's own directory on the search path**.
///
/// Windows has no `RTLD_LOCAL`/`RTLD_GLOBAL` distinction: a loaded DLL's exports are visible to the
/// whole process, which is the behaviour the module needs and the reason an extension resolves here
/// without an equivalent flag.
///
/// What Windows *does* not do is search the loading DLL's own directory. Plain `Library::new` is
/// `LoadLibraryExW(path, NULL, 0)`, which resolves a module's dependencies against the **process**
/// search order, so a package whose engine sits beside the module fails with
/// `ERROR_MOD_NOT_FOUND` on any machine that does not already have PHP on `PATH` — and succeeds on
/// the machine that built it. That is the same bug `volucer-module`'s loader had; measured, and
/// `LOAD_WITH_ALTERED_SEARCH_PATH` is the flag that fixes it.
#[cfg(windows)]
unsafe fn load_globally(path: &Path) -> Result<Library, String> {
    use libloading::os::windows::{Library as OsLibrary, LOAD_WITH_ALTERED_SEARCH_PATH};

    let library = unsafe { OsLibrary::load_with_flags(path, LOAD_WITH_ALTERED_SEARCH_PATH) }
        .map_err(|e| format!("LoadLibrary({}): {e}", path.display()))?;
    Ok(library.into())
}

fn main() {
    match run() {
        Ok(()) => println!("\ndirect load: PASS"),
        Err(err) => {
            eprintln!("\ndirect load: FAIL: {err}");
            std::process::exit(1);
        }
    }
}

fn run() -> Result<(), String> {
    let module_path = module_path()?;
    println!("module:  {}", module_path.display());

    // SAFETY: `load` verifies the ABI version before anything is called through it.
    let module = unsafe { Module::load(&module_path)? };

    // 1. ABI version, checked before any other call — the order the header asks a host to follow.
    let abi = unsafe { (module.version)() };
    println!("abi:     {abi}");
    if abi != VM_ABI_VERSION {
        return Err(format!(
            "module speaks ABI {abi}, this loader speaks {VM_ABI_VERSION}"
        ));
    }

    // 2. Identity, including whether an engine is really linked.
    let mut identity = VmIdentity::default();
    let rc = unsafe { (module.identity)(&mut identity) };
    if rc != VM_OK {
        return Err(format!("vm_identity failed ({rc}): {}", module.error()));
    }
    // SAFETY: the module owns these buffers for the process's life.
    let language = unsafe { slice_str(identity.language, identity.language_len) };
    let version = unsafe { slice_str(identity.version, identity.version_len) };
    println!(
        "identity: {language} {version} (linked={}, zts={}, module_api={})",
        identity.linked, identity.thread_safe, identity.module_api
    );
    if identity.linked == 0 {
        return Err(
            "the module reports no linked PHP engine, so there is nothing to load. Build it with \
             PHP_SDK_PATH pointing at a shared (--enable-embed=shared) SDK."
                .to_string(),
        );
    }
    if identity.thread_safe == 0 {
        return Err("the module's engine is not thread safe; the ABI requires ZTS".to_string());
    }

    // 3. Start the engine. `extension_dir` and `extension` are PHP_INI_SYSTEM, so they can only be
    // set here — before startup — which is why the extension checks are driven through INI.
    let extension_dir = std::env::var_os("VOLUCER_TEST_EXTENSION_DIR").map(PathBuf::from);
    let extension =
        std::env::var("VOLUCER_TEST_EXTENSION").unwrap_or_else(|_| "dltest".to_string());

    let mut ini = String::new();
    if let Some(dir) = &extension_dir {
        // Forward slashes work on both platforms and avoid the escaping an ini file would need.
        let dir = dir.display().to_string().replace('\\', "/");
        ini.push_str(&format!("extension_dir={dir}\n"));
        ini.push_str(&format!("extension={extension}\n"));
        println!("ini:      extension_dir={dir} extension={extension}");
    }
    ini.push_str("display_errors=stderr\nlog_errors=1\n");

    let ini_c = CString::new(ini).map_err(|_| "ini contains a NUL".to_string())?;
    let config = VmConfig {
        config: ini_c.as_ptr(),
        config_len: ini_c.as_bytes().len(),
        log: Some(log_sink),
    };

    let rc = unsafe { (module.start)(&config) };
    if rc != VM_OK {
        return Err(format!("vm_start failed ({rc}): {}", module.error()));
    }
    println!("engine:  started");

    // 4. Attach this thread, as the ABI requires before any request.
    let rc = unsafe { (module.thread_attach)() };
    if rc != VM_OK {
        return Err(format!(
            "vm_thread_attach failed ({rc}): {}",
            module.error()
        ));
    }

    let workdir = workdir();
    let mut failures: Vec<String> = Vec::new();

    // 5. A plain request: the request path end to end.
    let script = workdir.join("hello.php");
    write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\nhttp_response_code(201);\necho 'hello from embedded php';\n",
    )?;
    match execute(&module, &script, "GET", "", None) {
        Ok(answer) => {
            println!(
                "\nhello.php: status={} body={:?}",
                answer.status, answer.body
            );
            if answer.status != 201 {
                failures.push(format!("expected status 201, got {}", answer.status));
            }
            if answer.body != "hello from embedded php" {
                failures.push(format!("unexpected body {:?}", answer.body));
            }
        }
        Err(err) => failures.push(err),
    }

    // 6. The extension, asked at run time through dl(). This is the check that a shared object's
    // engine symbols are visible to it, which only holds when the module was loaded RTLD_GLOBAL.
    if extension_dir.is_some() {
        let script = workdir.join("dl.php");
        write(
            &script,
            &format!(
                "<?php\nheader('Content-Type: text/plain');\n\
                 if (!extension_loaded('{extension}')) {{ dl('{extension}'); }}\n\
                 echo extension_loaded('{extension}') ? 'loaded' : 'missing';\n"
            ),
        )?;
        match execute(&module, &script, "GET", "", None) {
            Ok(answer) => {
                println!("dl.php:    status={} body={:?}", answer.status, answer.body);
                if answer.body != "loaded" {
                    failures.push(format!(
                        "dl('{extension}') did not report the extension as loaded (body {:?})",
                        answer.body
                    ));
                }
            }
            Err(err) => failures.push(err),
        }
    } else {
        println!("\n(extension check skipped: VOLUCER_TEST_EXTENSION_DIR is unset)");
    }

    // 7. A POST with a body, so the content-type plumbing is exercised rather than assumed.
    let script = workdir.join("post.php");
    write(
        &script,
        "<?php\nheader('Content-Type: text/plain');\necho strtoupper(file_get_contents('php://input'));\n",
    )?;
    match execute(&module, &script, "POST", "a body", Some("text/plain")) {
        Ok(answer) => {
            println!("post.php:  status={} body={:?}", answer.status, answer.body);
            if answer.body != "A BODY" {
                failures.push(format!("POST body round trip gave {:?}", answer.body));
            }
        }
        Err(err) => failures.push(err),
    }

    // 8. Shut down in the documented order: detach this thread, then stop on the thread that
    // started. Module shutdown reads the starting thread's PHP globals, so the order matters.
    unsafe { (module.thread_detach)() };
    let rc = unsafe { (module.stop)() };
    if rc != VM_OK {
        failures.push(format!("vm_stop failed ({rc})"));
    }

    let _ = std::fs::remove_dir_all(&workdir);

    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n  - "))
    }
}

/// One response, copied into owned Rust values.
struct Answer {
    status: c_int,
    body: String,
}

/// Run one request and copy the answer out before freeing the module's buffers.
fn execute(
    module: &Module,
    script: &Path,
    method: &str,
    body: &str,
    content_type: Option<&str>,
) -> Result<Answer, String> {
    let script = script.to_string_lossy().into_owned();
    let script_c = CString::new(script.clone()).map_err(|_| "script path contains a NUL")?;
    let method_c = CString::new(method).map_err(|_| "method contains a NUL")?;
    let body_c = CString::new(body).map_err(|_| "body contains a NUL")?;
    let content_type_c = content_type
        .map(CString::new)
        .transpose()
        .map_err(|_| "content type contains a NUL")?;

    // A minimal $_SERVER, which is what a framework's front controller reads first.
    let pairs: Vec<(CString, CString)> = [
        ("REQUEST_METHOD", method),
        ("SCRIPT_FILENAME", script.as_str()),
        ("REMOTE_ADDR", "127.0.0.1"),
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
        // The URI is the script's file name here: a direct call has no routing layer above it, and
        // this example deliberately does not invent one.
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
    let rc = unsafe { (module.execute)(&request, &mut response) };
    if rc != VM_OK {
        return Err(format!("vm_execute failed ({rc}): {}", module.error()));
    }

    // Copied before the free, because every pointer in `response` is owned by the module.
    let answer = Answer {
        status: response.status,
        body: unsafe { slice_str(response.body, response.body_len) }.to_string(),
    };
    let outcome = response.outcome;
    let had_fatal = response.had_fatal;
    unsafe { (module.response_free)(&mut response) };

    if outcome != VM_OUTCOME_OK {
        return Err(format!(
            "the request did not complete: outcome {outcome}, status {}{}",
            answer.status,
            if had_fatal != 0 {
                " (PHP recorded a fatal error)"
            } else {
                ""
            }
        ));
    }
    Ok(answer)
}

/// The module's path: `VOLUCER_PHP_MODULE`, or the platform's default artifact name.
fn module_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("VOLUCER_PHP_MODULE") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "VOLUCER_PHP_MODULE={} is not a file",
            path.display()
        ));
    }

    // The example's binary lives in `target/<profile>/examples`, and the module is one directory up.
    //
    // **The current platform's name is tried first, and that order is load-bearing.** All three
    // candidates are looked for because the artifact prefix differs per platform, but on a machine
    // where `target/` is shared between platforms they can coexist: measured with Linux (WSL) and
    // Windows building into this same `target/release`, where `libvolucer_php.so` from the Linux
    // build was tried before `volucer_php.dll` and the example failed with a bare
    // `LoadLibraryExW failed` -- a Windows load error naming a *Linux* file. Preferring the running
    // platform's own artifact makes the cross-platform case correct, and the error message below
    // names every path it tried so a wrong pick is visible rather than mysterious.
    let mut dir = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "examples") {
        dir.pop();
    }
    let native = if cfg!(windows) {
        "volucer_php.dll"
    } else if cfg!(target_os = "macos") {
        "libvolucer_php.dylib"
    } else {
        "libvolucer_php.so"
    };
    let others: Vec<&str> = [
        "libvolucer_php.so",
        "volucer_php.dll",
        "libvolucer_php.dylib",
    ]
    .into_iter()
    .filter(|name| *name != native)
    .collect();
    let mut tried = Vec::new();
    for name in std::iter::once(native).chain(others) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
        tried.push(candidate.display().to_string());
    }
    Err(format!(
        "no module found; tried {}. Set VOLUCER_PHP_MODULE to the built shared object.",
        tried.join(", ")
    ))
}

/// A scratch directory for the scripts this example writes.
fn workdir() -> PathBuf {
    let dir = std::env::var_os("VOLUCER_PHP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("volucer-php-direct-load"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn write(path: &Path, contents: &str) -> Result<(), String> {
    std::fs::write(path, contents).map_err(|e| format!("writing {}: {e}", path.display()))
}

/// Read a `(ptr, len)` string the module or a PHP call owns.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes, or NULL with a zero length.
unsafe fn slice_str<'a>(ptr: *const c_char, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).unwrap_or("<not utf-8>")
}

/// Receives PHP's error-log lines, so a warning during a request is visible here.
extern "C" fn log_sink(message: *const c_char, len: usize) {
    // SAFETY: the module promises a valid pointer for `len` bytes for the duration of the call.
    let text = unsafe { slice_str(message, len) };
    for line in text.lines() {
        println!("  php: {line}");
    }
}
