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

/* What this module can do beyond the required per-request path, reported by
 * vm_capabilities().
 *
 * The per-request path is not a capability: every module must serve
 * vm_execute(). These describe optional entry points, which is why the symbols
 * are optional too — a host resolves vm_worker_run lazily and refuses a worker
 * backend only when it is actually asked to run one. That is what lets this
 * header grow without moving VM_ABI_VERSION, and lets an older module keep
 * loading. */
enum {
    /* `vm_worker_run` is exported, and this engine can keep one PHP request
     * alive across many HTTP requests. */
    VM_CAP_WORKER = 1,
    /* `vm_execute_deferred` and `vm_request_finish` are exported: a per-request
     * answer can be delivered while the PHP request is still open, and torn down
     * afterwards (what fastcgi_finish_request() gives php-fpm). */
    VM_CAP_DEFERRED_FINISH = 2,
    /* This module's vm_worker_request has the trailing WebSocket fields below and
     * its envelope exposes them. A host writes those fields only to a module that
     * advertises this bit; an older module's struct is shorter, and writing past
     * it would overrun the module's storage. An older host writes only the fields
     * it knows, leaving the trailing ones zero (VM_WS_NONE), because the module
     * zeroes the struct before take_request. */
    VM_CAP_WEBSOCKET_EVENT = 4,
    /* Request bodies can be pulled in chunks instead of arriving as one buffer:
     * vm_execute_streaming() (with a vm_body_source) for per-request execution,
     * and the trailing body_streamed field of vm_worker_request plus the
     * read_body / open_response / write_response_chunk / end_response callbacks
     * of vm_worker_ops for worker lanes. A module that advertises this bit was
     * built from a header that also carries the WebSocket fields, so the host
     * writes the full vm_worker_request to it. */
    VM_CAP_STREAM_REQUEST_BODY = 8,
    /* The module exports the response-streaming callbacks of vm_worker_ops
     * (open_response / write_response_chunk / end_response are only called from
     * PHP when they are set, so advertising this is separate from
     * VM_CAP_STREAM_REQUEST_BODY). */
    VM_CAP_STREAM_RESPONSE = 16
};

/* Values for vm_worker_request.ws_kind. Zero means an ordinary request. */
enum {
    VM_WS_NONE = 0,
    VM_WS_OPEN = 1,
    VM_WS_MESSAGE = 2,
    VM_WS_CLOSE = 3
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
    VM_OUTCOME_TIMEOUT = -4,
    /* The streamed request body failed before the script could use it (too
     * large, stalled, or aborted). No application code ran; status is 413, 408
     * or 502 and the body is a short explanation. */
    VM_OUTCOME_BODY_ERROR = -5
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
    /* Trailing fields, written only to a module advertising
     * VM_CAP_STREAM_REQUEST_BODY. When body_streamed is non-zero the body is
     * pulled through the vm_body_source passed to vm_execute_streaming(); body
     * is NULL and body_len is 0. content_length is the length the client
     * declared, or -1 when it declared none (chunked). */
    int body_streamed;
    long long content_length;
} vm_request;

/* Pulls one request's body in chunks. Used by vm_execute_streaming(); the
 * module calls read_body during php_request_startup() (PHP's rfc1867 multipart
 * parser) and whenever the script reads php://input, so the same native upload
 * API works without buffering the whole body.
 *
 * read_body fills up to `count` bytes: > 0 bytes read, 0 end of body, -2 too
 * large, -3 timed out, -1 read error. It may block (backpressure and the
 * server's body_read_timeout live there) and must not unwind. */
typedef struct {
    long (*read_body)(char *buffer, size_t count, void *context);
    void *context;
} vm_body_source;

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
    /* Module-specific configuration text, passed through unchanged. The PHP
     * module reads it as php.ini lines ("key=value\n..."). Applied before the
     * engine starts, which is the only moment PHP_INI_SYSTEM directives such as
     * extension_dir or opcache.memory_consumption can be set. NULL when there
     * are none. */
    const char *config;
    size_t config_len;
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

/* Run one script and fill `out` with its response, LEAVING THE PHP REQUEST OPEN.
 *
 * Same arguments, validation and return codes as vm_execute(). On VM_OK the
 * response is complete and valid, and so are all the request's observable
 * effects (shutdown functions have run and output has been captured) — but
 * php_request_shutdown() has not run yet. The host delivers the answer, then
 * calls vm_request_finish() on the same thread, so destructors, extension
 * RSHUTDOWNs, session writes and the INI restore overlap the client write
 * instead of delaying it.
 *
 * Every VM_OK return must be paired with exactly one vm_request_finish() on
 * the same thread before the next vm_execute()/vm_execute_deferred(). A VM_ERR_*
 * return leaves no request open. Advertised by VM_CAP_DEFERRED_FINISH. */
VM_API int vm_execute_deferred(const vm_request *request, vm_response *out);

/* vm_execute() with the request body pulled through `body` instead of read
 * from request->body. Advertised by VM_CAP_STREAM_REQUEST_BODY.
 *
 * Same validation, return codes and outcomes as vm_execute(), plus
 * VM_OUTCOME_BODY_ERROR (status 413/408/502) when the body source fails before
 * the script can run. */
VM_API int vm_execute_streaming(const vm_request *request,
                                const vm_body_source *body,
                                vm_response *out);

/* Tear down the request vm_execute_deferred() left open on this thread.
 *
 * Returns 1 when a request was active and has been shut down, 0 when there was
 * none. Idempotent, and safe on a thread that never ran a deferred request. */
VM_API int vm_request_finish(void);

/* Release a response's allocations and zero the struct. Safe to call twice, and
 * safe to call on a zeroed struct. */
VM_API void vm_response_free(vm_response *response);

/* Why the last failing call in THIS thread failed, as a NUL-terminated string,
 * or "" when there is nothing to report. The pointer stays valid until the next
 * failing call on the same thread. */
VM_API const char *vm_last_error(void);

/* -------------------------------------------------------------------------
 * Worker mode (optional)
 * -------------------------------------------------------------------------
 *
 * Per-request mode re-enters PHP's request lifecycle for every HTTP request:
 * php_request_startup(), the script, php_request_shutdown(). That is honest and
 * it is what vm_execute() does — but it also means the application's bootstrap
 * (autoload, framework kernel, container) runs once per request. For a PHP
 * application that is most of the cost.
 *
 * Worker mode inverts control. The ENTRYPOINT SCRIPT stays resident inside ONE
 * PHP request for the life of the process, and loops:
 *
 *     <?php
 *     $kernel = new App\Kernel();        // boot once
 *     while (($request = \Volucer\Worker\take_request()) !== null) {
 *         $response = $kernel->handle($request);
 *         \Volucer\Worker\send_response(
 *             $response->status,
 *             $response->headers,
 *             $response->body,
 *         );
 *     }
 *
 * Everything above the loop runs once per lane instead of once per request.
 * The per-request cost is the two function calls and whatever the application
 * itself does.
 *
 * # What the host provides, and what the module provides
 *
 * The module owns PHP: the engine lifecycle, the resident request, the native
 * functions registered at module startup, and the per-iteration reset of the
 * SAPI state that php_request_shutdown() would otherwise have cleared.
 *
 * The host owns requests: where the next one comes from, and where the answer
 * goes. That is what vm_worker_ops is for — a table of callbacks the host fills
 * in before calling vm_worker_run(), which the module's take_request() and
 * send_response() invoke. The direction is deliberately this way round: the
 * module cannot know the host's queue, and a host can only ever be the callee of
 * a function it published.
 *
 * # Lifetime rules
 *
 *   - Every pointer in vm_worker_request is borrowed from the host and is only
 *     valid for the duration of the take_request call that produced it, EXCEPT
 *     the pointers the module must keep: the ones reachable through the values a
 *     script may stash. In practice: the host must keep its storage alive until
 *     the matching send_response for that request has returned. Both ePHPm and
 *     the Volucer lane pool already do exactly that for a different reason.
 *   - send_response is called at most once per request. A script that exits or
 *     bails out without calling it leaves the host to synthesize an answer, as
 *     it must for any worker protocol.
 *   - Neither callback may unwind, and neither may call back into this ABI.
 *
 * # Failure behaviour
 *
 * The resident request is never torn down between iterations, so a bailout
 * inside it is not something that can be caught and continued: the executor's
 * state is already suspect. vm_worker_run returns VM_OUTCOME_BAILOUT (or
 * VM_OUTCOME_TIMEOUT) and the lane is discarded and replaced. The host must not
 * call vm_worker_run again on that thread.
 */

/* One HTTP request, borrowed by the module from the host's take_request
 * callback and handed to the script as a \Volucer\Worker\Envelope.
 *
 * The field set matches vm_request's on purpose, so a host marshals a request
 * one way for both modes. `script` is absent: a worker's script is fixed at
 * vm_worker_run time, which is the whole point of the mode. */
typedef struct {
    const char *method;
    size_t method_len;
    const char *uri;
    size_t uri_len;
    /* The path, without the query string. */
    const char *path;
    size_t path_len;
    /* Without the leading '?'. NULL or empty means no query string. */
    const char *query;
    size_t query_len;
    const char *content_type;
    size_t content_type_len;
    const char *cookie;
    size_t cookie_len;
    const char *body;
    size_t body_len;
    /* $_SERVER entries: the CGI variables plus the HTTP_* ones. */
    const vm_pair *server;
    size_t server_count;
    /* The request headers, separately from `server`. Present because a worker
     * adapter wants the headers as headers — building them back out of the
     * HTTP_* entries is a lossy round trip. May be NULL when header_count is 0. */
    const vm_pair *headers;
    size_t header_count;
    /* The WebSocket event this request reports, present when the module
     * advertises VM_CAP_WEBSOCKET_EVENT. ws_connection is the registry id,
     * ws_kind one of the VM_WS_* values, ws_binary whether a message arrived
     * as a binary frame. Zeroed (ws_kind == VM_WS_NONE) on ordinary requests. */
    unsigned long long ws_connection;
    int ws_kind;
    int ws_binary;
    /* Trailing field, written only to a module advertising
     * VM_CAP_STREAM_REQUEST_BODY. Non-zero means the body is pulled via the
     * host's read_body callback; body is NULL and body_len is 0. */
    int body_streamed;
} vm_worker_request;

/* The answer to one vm_worker_request.
 *
 * Same ownership rule as vm_response: the host fills the struct, the module
 * reads it during the call, and the module frees nothing. Built by the host on
 * its own stack and handed to vm_worker_run's ops. */
typedef struct {
    /* The HTTP status. Values <= 0 mean "the script set none", and the host
     * chooses (200, or 302 when a Location is present). */
    int status;
    const vm_header *headers;
    size_t header_count;
    const char *body;
    size_t body_len;
} vm_worker_response;

/* The callbacks a host publishes for one lane. Filled in before vm_worker_run
 * and not modified while it runs; the module keeps no copy beyond the call.
 *
 * Both are required. A host with a NULL for either is refused by
 * vm_worker_run rather than serving requests whose answers go nowhere. */
typedef struct {
    /* Block until the next request is routed to this lane.
     *
     * Returns 1 and fills `out` when a request is available, 0 when the lane
     * should end its loop (graceful drain, recycle, or shutdown), or a negative
     * VM_ERR_* value on failure.
     *
     * `out` is zeroed by the module before the call. Every pointer it writes
     * must stay valid until this lane's matching send_response has returned.
     *
     * The module calls this from a plain OS thread, inside PHP, with no async
     * runtime in scope: blocking is the expected behaviour, and it is where an
     * idle lane waits. */
    int (*take_request)(vm_worker_request *out, void *context);

    /* Deliver one response.
     *
     * Called at most once per request. `response` is only valid for the
     * duration of the call; a host that needs the body copies it. Refused once
     * open_response() has opened a stream for the request. */
    void (*send_response)(const vm_worker_response *response, void *context);

    /* Passed back to both callbacks unchanged. */
    void *context;

    /* Trailing callbacks, present only when the module advertises
     * VM_CAP_STREAM_REQUEST_BODY (read_body) or VM_CAP_STREAM_RESPONSE
     * (the response callbacks). A host that predates them passes a shorter
     * struct; the module only calls one when PHP asks for it, which can only
     * happen through a host that filled these fields. */
    /* Pull the next request body chunk of at most `max` bytes: 1 chunk, 0 end,
     * -2 too large, -3 timed out, -1 read error. `*data` stays valid until the
     * next read_body or send_response/end_response on this lane. Used only when
     * the request's body_streamed is non-zero. */
    int (*read_body)(const char **data, size_t *len, size_t max, void *context);
    /* Open a streamed response: 1 accepted, 0 host will buffer the whole body
     * (relay policy refused), negative on error. */
    int (*open_response)(int status, const vm_header *headers, size_t header_count,
                         void *context);
    /* Write one response chunk: 1 written, 0 receiver gone (client
     * disconnected), negative on error. */
    int (*write_response_chunk)(const char *data, size_t len, void *context);
    /* Finish the response opened by open_response(). Called exactly once;
     * complete = 0 truncates the response. */
    void (*end_response)(int complete, void *context);
} vm_worker_ops;

/* Report which optional capabilities this module has. Additive: an older
 * host that does not call this keeps working, and a module built without
 * worker support simply omits VM_CAP_WORKER.
 *
 * Returns a bitmask of VM_CAP_* values, or 0 for a module with no optional
 * entry points. */
VM_API unsigned vm_capabilities(void);

/* Boot the entrypoint script once and run this lane's request loop.
 *
 * Blocks for the whole life of the lane: the script's while-loop is what hands
 * control back, so this returns only when the loop ended (take_request returned
 * 0), the script exited, or it bailed out.
 *
 * `entrypoint` is an absolute path. `ops` must be non-NULL and must outlive the
 * call. The calling thread must already have called vm_thread_attach().
 *
 * Returns VM_OK when the script's own loop ended cleanly, or one of the
 * VM_OUTCOME_* values describing how it ended otherwise — which is also its
 * return value in the success case rather than an error code, matching
 * vm_execute()'s convention. A VM_ERR_* value means no request was ever served
 * and the lane must not be retried on this thread.
 *
 * After a VM_OUTCOME_BAILOUT or VM_OUTCOME_TIMEOUT return, this lane is
 * finished: the resident request cannot be torn down safely, so the host must
 * detach the thread and let it exit. */
VM_API int vm_worker_run(const char *entrypoint, const vm_worker_ops *ops);

#ifdef __cplusplus
}
#endif

#endif /* VOLUCER_PHP_MODULE_H */
