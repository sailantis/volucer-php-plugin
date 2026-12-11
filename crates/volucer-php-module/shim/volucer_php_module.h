/*
 * volucer_php_module — the loadable PHP module's C ABI.
 *
 * This is the only contract between a host (Volucer) and the PHP plugin. It is
 * deliberately narrow and versioned, and it never names a PHP or Zend type: a
 * host that includes this header does not need PHP's headers, PHP's libraries,
 * or a matching compiler.
 *
 * What the module is: one PHP engine per process, plus the per-thread
 * registration each host thread needs before it can run a request. It is the
 * mod_php shape — PHP runs in the host's address space, so a request costs a
 * function call rather than a socket round trip.
 *
 * What it is not: crash isolated. A PHP bailout, timeout or memory-limit error
 * is contained and reported; a fault inside a native extension terminates the
 * host process. A host that needs isolation must run the module in a separate
 * process (that is what `volucer-php-host` is for).
 *
 * Threading contract:
 *
 *   1. vm_start() is called ONCE, from one thread, before any other thread
 *      touches this ABI.
 *   2. Every thread that will serve requests calls vm_thread_attach() first and
 *      vm_thread_detach() before it exits.
 *   3. vm_execute() may be called concurrently from any number of attached
 *      threads; the engine is built with Zend Thread Safety.
 *   4. vm_stop() is called from the SAME thread that called vm_start(), after
 *      every other thread has detached. Module shutdown reads the starting
 *      thread's PHP globals.
 *
 * Loading contract:
 *
 *   Load the module with global symbol visibility (`RTLD_GLOBAL` on Unix, which is
 *   the default on Windows). Measured, and narrower than "extensions need it":
 *
 *   - An extension loaded THROUGH PHP (`extension=`, `dl()`) resolves against the
 *     engine, because the engine is a NEEDED dependency of this module and PHP's
 *     own dlopen runs inside the engine's scope. It works even under RTLD_LOCAL.
 *   - An extension loaded BY THE HOST from the main program's scope does not.
 *     Measured: RTLD_LOCAL gives "undefined symbol:
 *     zend_wrong_parameters_count_error"; RTLD_GLOBAL loads it.
 *
 *   So RTLD_GLOBAL is required for the case a host can hit — preloading, a shared
 *   extension cache, anything opened outside PHP — and is the recommended default.
 */

#ifndef VOLUCER_PHP_MODULE_H
#define VOLUCER_PHP_MODULE_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Bump the major number for any incompatible change to a struct or an
 * entry point below. A host that sees an unexpected number must refuse to use
 * the module rather than guess. */
#define VM_ABI_VERSION 1

#if defined(_WIN32)
#  define VM_API __declspec(dllexport)
#else
#  define VM_API __attribute__((visibility("default")))
#endif

/* Return codes that are NOT request outcomes.
 *
 * Zero is success and every failure is negative, so a host can test `rc < 0`
 * without knowing which call it made. Request outcomes are separate and are
 * reported in vm_response.outcome. */
enum {
    VM_OK = 0,
    /* No engine is running: vm_start() was not called, or vm_stop() already
     * ended it. */
    VM_ERR_NOT_STARTED = -1,
    /* vm_start() was called twice. One engine per process. */
    VM_ERR_ALREADY_STARTED = -2,
    /* PHP refused to start. vm_last_error() says why. */
    VM_ERR_START_FAILED = -3,
    /* This thread never called vm_thread_attach(). */
    VM_ERR_NOT_ATTACHED = -4,
    /* php_request_startup() failed, so no request ran and no response is
     * valid. The body could not be parsed, or a module's RINIT bailed out. */
    VM_ERR_REQUEST_STARTUP = -5,
    /* A required pointer was NULL, a length was impossible, or a string was not
     * valid UTF-8. The host passed something this ABI cannot interpret. */
    VM_ERR_BAD_ARGUMENT = -6,
    /* The module caught a Rust panic at the boundary rather than unwinding into
     * the host. Treat as a bug in the plugin. */
    VM_ERR_PANIC = -7,
    /* This build has no PHP engine linked (PHP_SDK_PATH was unset when the
     * module was built). */
    VM_ERR_NO_ENGINE = -8
};

/* How one request ended, reported in vm_response.outcome.
 *
 * These are distinct from the return codes above: a request that called exit()
 * or timed out has a *trustworthy* answer, and only `VM_ERR_*` means the host
 * got nothing usable. */
enum {
    /* The script ran to completion. The response is complete. */
    VM_OUTCOME_OK = 0,
    /* exit()/die(). The response is complete and keeps whatever status the
     * script set. Not an error. */
    VM_OUTCOME_EXIT = -2,
    /* A zend_bailout() unwound the script: OOM, a resource limit, OPcache, or
     * an extension bailing out directly. The body is TRUNCATED and the status
     * is 500. */
    VM_OUTCOME_BAILOUT = -3,
    /* max_execution_time fired. Unwinds like a bailout, but the body is a
     * complete error page rather than a truncated one. */
    VM_OUTCOME_TIMEOUT = -4
};

/* One name/value pair, used for both request server variables and response
 * headers. Pointers are not NUL-terminated; the lengths are authoritative. */
typedef struct {
    const char *name;
    size_t name_len;
    const char *value;
    size_t value_len;
} vm_pair;

/* One request, borrowed by the module for the duration of the call.
 *
 * Every pointer must stay valid until vm_execute() returns. Strings are
 * borrowed rather than copied, so a host that already owns UTF-8 bytes pays no
 * serialization and no allocation at this boundary.
 *
 * A NULL `content_type` means "no body to parse", which is a different claim
 * from an empty one. */
typedef struct {
    const char *method;
    size_t method_len;
    const char *uri;
    size_t uri_len;
    /* Without the leading '?'. NULL or empty means no query string. */
    const char *query;
    size_t query_len;
    /* NULL means this request has no body. */
    const char *content_type;
    size_t content_type_len;
    /* The raw Cookie header value, or NULL. */
    const char *cookie;
    size_t cookie_len;
    /* The whole request body. May be NULL when body_len is 0. */
    const char *body;
    size_t body_len;
    /* Absolute path of the script to execute. Required. */
    const char *script;
    size_t script_len;
    /* $_SERVER entries. May be NULL when server_count is 0. */
    const vm_pair *server;
    size_t server_count;
    /* Wall-clock budget for the script. <= 0 means no limit, matching PHP's
     * own max_execution_time=0. */
    long timeout_seconds;
} vm_request;

/* One response header. Pointers are owned by the response and are released by
 * vm_response_free(). */
typedef struct {
    const char *name;
    size_t name_len;
    const char *value;
    size_t value_len;
} vm_header;

/* The answer to one request.
 *
 * The host allocates this struct (on its stack, usually) and the module fills
 * it in. Every pointer inside stays valid until vm_response_free() is called;
 * that call releases the module's allocations and zeroes the struct, so calling
 * it twice is harmless.
 *
 * `owner` is module-private bookkeeping. A host must not read or write it. */
typedef struct {
    int outcome;
    int status;
    const char *body;
    size_t body_len;
    vm_header *headers;
    size_t header_count;
    /* PHP's error-log lines for this request, newline-joined. */
    const char *log;
    size_t log_len;
    /* Non-zero when PHP recorded a fatal-level error, even if the status did
     * not change. */
    int had_fatal;
    void *owner;
} vm_response;

/* Receives PHP's error-log lines. Called from inside PHP, so it must not call
 * back into this ABI and must not unwind. */
typedef void (*vm_log_sink)(const char *message, size_t len);

/* What vm_start() needs. A NULL pointer means "all defaults". */
typedef struct {
    /* Extra php.ini lines, "key=value\n...". Applied before the engine starts,
     * which is the only moment PHP_INI_SYSTEM directives such as extension_dir
     * or opcache.memory_consumption can be set. NULL when there are none. */
    const char *ini;
    size_t ini_len;
    /* Installed before the engine starts, so module startup messages reach it.
     * NULL discards them. */
    vm_log_sink log;
} vm_config;

/* What the module is. Filled by vm_identity_info().
 *
 * **The tag is `vm_identity_info`, not `vm_identity`, and that is not cosmetic.**
 * In C a struct tag, a typedef name and a function name share one namespace, so
 * `} vm_identity;` next to `int vm_identity(...)` is a compile error — the header
 * could be included from C++ but not from C, which defeated its purpose. It was
 * found by including this header from the host benchmark, and
 * `tests/abi.rs::the_header_compiles_as_c` now compiles it on every run. */
typedef struct {
    int abi_version;
    /* Non-zero when a PHP engine is linked into this build. When zero, every
     * other call returns VM_ERR_NO_ENGINE and nothing else is meaningful. */
    int linked;
    /* Non-zero when the engine was built with Zend Thread Safety. A module
     * that reports zero cannot serve concurrent requests. */
    int thread_safe;
    /* The Zend module API the engine was built against. A PHP extension must
     * match it exactly. */
    int module_api;
    /* Always "php". Not NUL-terminated. */
    const char *language;
    size_t language_len;
    /* The PHP version, e.g. "8.5.13". Not NUL-terminated. */
    const char *version;
    size_t version_len;
} vm_identity_info;

/* -------------------------------------------------------------------------
 * Lifecycle
 * ------------------------------------------------------------------------- */

/* The ABI this module implements. Check before calling anything else: a host
 * that expects a different major number must not proceed. */
VM_API int vm_abi_version(void);

/* Describe this module. Returns VM_OK, or VM_ERR_BAD_ARGUMENT when `out` is
 * NULL. Valid before vm_start().
 *
 * The entry point keeps the name `vm_identity`; only the struct tag changed. */
VM_API int vm_identity(vm_identity_info *out);

/* Start PHP in this process. Call once, from one thread.
 *
 * Returns VM_OK, VM_ERR_ALREADY_STARTED, VM_ERR_NO_ENGINE or
 * VM_ERR_START_FAILED; the last two are explained by vm_last_error(). */
VM_API int vm_start(const vm_config *config);

/* Stop PHP. Call from the thread that called vm_start(), after every other
 * thread has detached and after no further requests will be made.
 *
 * Safe to call when never started, and safe to call twice. The process must not
 * run any more PHP afterwards. */
VM_API int vm_stop(void);

/* -------------------------------------------------------------------------
 * Per-thread registration
 * ------------------------------------------------------------------------- */

/* Register the calling thread with the engine and give it its own PHP globals.
 * Idempotent. Returns VM_OK on success, VM_ERR_NOT_STARTED before vm_start()
 * or after vm_stop(). */
VM_API int vm_thread_attach(void);

/* Release the calling thread's PHP state. A request still open on the thread is
 * shut down first, so a host recovering from a failed request may skip
 * finishing it — though finishing eagerly is preferred, because destructors and
 * session writes then happen before the next request rather than inside it. */
VM_API void vm_thread_detach(void);

/* -------------------------------------------------------------------------
 * One request
 * ------------------------------------------------------------------------- */

/* Run one script on the calling thread and fill `out` with its response.
 *
 * The caller must have called vm_thread_attach() on this thread. Returns
 * VM_OK when `out` holds a response (including exit and bailout outcomes, which
 * are described by out->outcome, not by the return code), or a VM_ERR_* value
 * when it does not.
 *
 * On VM_OK the host must call vm_response_free(out) exactly once. */
VM_API int vm_execute(const vm_request *request, vm_response *out);

/* Release a response's allocations and zero the struct. Safe to call twice, and
 * safe to call on a zeroed struct. */
VM_API void vm_response_free(vm_response *response);

/* Why the last failing call in THIS thread failed, as a NUL-terminated string,
 * or "" when there is nothing to report. The pointer stays valid until the next
 * failing call on the same thread. */
VM_API const char *vm_last_error(void);

#ifdef __cplusplus
}
#endif

#endif /* VOLUCER_PHP_MODULE_H */
