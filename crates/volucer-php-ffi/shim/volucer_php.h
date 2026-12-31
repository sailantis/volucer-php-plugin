/*
 * volucer_php — the C SAPI shim that embeds one PHP engine per process.
 *
 * This is the ONLY place in the plugin where PHP's structs, macros and bailout
 * machinery are touched. Everything above it is Rust. The surface is kept
 * deliberately small: fill in a request, execute, read the response, and never
 * pass a Zend structure across the boundary.
 *
 * Why a C shim at all: PHP reports every error by longjmp through
 * zend_try/zend_catch. A longjmp that crosses a Rust frame leaves Rust's
 * bookkeeping inconsistent and is undefined behaviour, so the SETJMP and every
 * PHP call that may bail out must live inside a C frame that Rust calls into
 * once. Zend's headers are also macro-heavy in ways that are impractical to
 * mirror by hand (TSRM ids, EG()/SG() indirection, ZTS vs NTS).
 *
 * Threading model: one engine per process, N execution threads. Each thread
 * must call vphp_thread_attach() before touching any PHP state and
 * vphp_thread_detach() before it exits. The engine itself is started once,
 * from a single thread, before any worker thread exists.
 */

#ifndef VOLUCER_PHP_H
#define VOLUCER_PHP_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Every entry point that is exported to Rust. On Windows the DLL boundary
 * needs an explicit import/export; a static link does not. */
#if defined(_WIN32)
#  define VPHP_API __declspec(dllexport)
#else
#  define VPHP_API __attribute__((visibility("default")))
#endif

/* How a request ended. Values are negative so that zero stays "fine", mirroring
 * Unix exit conventions and letting Rust match on a single integer. */
typedef enum {
    /* The script ran to completion. The captured response is complete. */
    VPHP_OK = 0,
    /* php_request_startup() failed: the body could not be parsed, or a module
     * RINIT bailed out. No request is active; the response is empty and the
     * caller must not treat it as a valid page. */
    VPHP_STARTUP_FAILED = -1,
    /* The script called exit()/die(). The response is complete and trustworthy,
     * and keeps whatever status the script set. Not an error. */
    VPHP_EXIT = -2,
    /* A zend_bailout() unwound the script: OOM, a resource limit, OPcache, or a
     * C extension calling zend_bailout() directly. The captured body is
     * TRUNCATED and the status has been forced to 500. */
    VPHP_BAILOUT = -3,
    /* max_execution_time fired. Unwinds like a bailout, but the captured body
     * is a legitimate error page (the "Maximum execution time exceeded" fatal
     * plus everything already printed) and is delivered with a 500. */
    VPHP_TIMEOUT = -4,
    /* The engine was never started, or was shut down. */
    VPHP_NO_ENGINE = -5,
    /* This thread never called vphp_thread_attach(). */
    VPHP_NOT_ATTACHED = -6,
    /* php_request_begin() was not called, or it failed. */
    VPHP_NO_REQUEST = -7,
    /* **This engine serves exactly one thread and one already has it.** Only an NTS
     * engine reports this: `ZEND_TLS` collapses to plain `static` there, so a second
     * `vphp_thread_attach()` would otherwise report success and share one executor,
     * one output buffer and one set of SAPI globals between lanes — which corrupts
     * responses intermittently rather than failing. A host must treat this as a
     * startup error it can report, never as a retry. */
    VPHP_THREAD_TAKEN = -8,
    /* The streamed request body failed (too large, timed out, read error)
     * before the script could use it. vphp_body_error_status() carries 413,
     * 408 or 502. */
    VPHP_BODY_ERROR = -9
} vphp_outcome;

/* One HTTP request, borrowed by the engine for the duration of the request.
 *
 * Every pointer must stay valid until vphp_request_finish() returns:
 * SG(request_info) keeps pointers into these strings, and sapi_deactivate()
 * drains any unread body through the read_post callback during shutdown.
 *
 * A NULL `content_type` is not the same as an empty one: PHP uses NULL to mean
 * "this request has no body to parse".
 */
typedef struct {
    const char *method;          /* "GET", "POST", ... */
    const char *uri;             /* "/path/to/thing", no query string */
    const char *query_string;    /* "a=1&b=2", or NULL/"" for none */
    const char *content_type;    /* NULL when there is no body */
    const char *cookie;          /* raw Cookie header value, or NULL */
    const char *body;            /* whole request body, or NULL */
    size_t body_len;
    const char *path_translated; /* absolute path of the script to run */
    /* $_SERVER entries as parallel arrays. PHP registers them during request
     * startup, so they must be set before vphp_request_begin(). There is no
     * fixed cap; PHP accepts any number of headers. */
    const char *const *server_keys;
    const char *const *server_vals;
    size_t server_count;
    /* Wall-clock budget for the script. <= 0 means no limit, matching PHP's
     * own max_execution_time=0. */
    long timeout_seconds;
    /* Non-zero when the body is pulled from the vphp_body_source passed to
     * vphp_execute_streaming(); body/body_len are then ignored.
     * content_length is the client-declared length, or -1 when unknown. */
    int body_streamed;
    long long content_length;
} vphp_request_info;

/* A request body pulled in chunks instead of supplied as a buffer. Fills up to
 * `count` bytes: > 0 bytes read, 0 end, -2 too large, -3 timed out, -1 read
 * error. May block; must not unwind. */
typedef struct {
    long (*read_body)(char *buffer, size_t count, void *context);
    void *context;
} vphp_body_source;

/* Receives PHP's error log lines. Called from inside PHP, so it must not call
 * back into PHP and must not unwind. */
typedef void (*vphp_log_sink)(const char *message, size_t len);

/* -------------------------------------------------------------------------
 * Engine lifecycle (process-wide, single-threaded, before any worker exists)
 * ------------------------------------------------------------------------- */

/* Start TSRM, the SAPI and the PHP modules.
 *
 * Returns VPHP_OK, or a negative value on failure; vphp_last_error() then
 * describes what went wrong. Calling this twice is refused rather than
 * attempted. */
VPHP_API int vphp_engine_start(void);

/* Shut the engine down. Safe to call when never started, and safe to call
 * twice. The process must not run any more PHP afterwards. */
VPHP_API void vphp_engine_stop(void);

/* The PHP version string ("8.5.13"), valid after a successful start. */
VPHP_API const char *vphp_version(void);

/* 1 if the engine was built with Zend Thread Safety. */
VPHP_API int vphp_is_thread_safe(void);

/* The Zend module API number the engine was built against (20250925 for
 * 8.5.x). Extensions must match it exactly. */
VPHP_API int vphp_module_api(void);

/* Outcome of the SQLite tuning done during engine startup:
 * `sqlite3_config(SQLITE_CONFIG_MEMSTATUS, 0)`, which removes the process-wide
 * mutex SQLite otherwise takes on every allocation (see `vphp_tune_sqlite` in
 * volucer_php.c).
 *
 * `0` = memory statistics are off; a positive SQLite error code = the call was
 * refused (`21` = `SQLITE_MISUSE`: SQLite was initialized before engine startup);
 * `-1` = no engine has started yet, or this build has no SQLite inside the engine
 * (Windows, where `pdo_sqlite.dll` links its own).
 *
 * Read-only; safe to call at any time. */
VPHP_API int vphp_sqlite_memstatus_result(void);

/* Why the last vphp_engine_start() failed, or "" when it succeeded. */
VPHP_API const char *vphp_last_error(void);

/* Install the log sink. Must be called before vphp_engine_start() so that
 * module startup messages reach it. */
VPHP_API void vphp_set_log_sink(vphp_log_sink sink);

/* Additional php.ini lines ("key=value\n...").
 *
 * MUST be called before vphp_engine_start(): PHP parses these at the end of
 * php_init_config(), which runs inside module startup. Setting them afterwards
 * has no effect, so this is not a runtime INI setter. Returns 0 on success,
 * -1 if the engine is already started or the string is too long. */
VPHP_API int vphp_set_ini_entries(const char *ini);

/* Set one INI directive on the running engine, at the stage the caller asks
 * for. Returns 0 on success. `stage` is a ZEND_INI_STAGE_* value; pass 1 for
 * ZEND_INI_STAGE_STARTUP to change a PHP_INI_SYSTEM directive, which is only
 * legal before the first request starts. */
VPHP_API int vphp_ini_set(const char *name, const char *value, int stage);

/* -------------------------------------------------------------------------
 * Per-thread lifecycle
 * ------------------------------------------------------------------------- */

/* Register the calling thread with TSRM and give it its own PHP globals.
 * Must be called on every thread that will serve requests, before anything
 * else here. Returns VPHP_OK, or VPHP_NO_ENGINE / a negative TSRM failure. */
VPHP_API int vphp_thread_attach(void);

/* Release the calling thread's PHP state. A request still open on the thread
 * is shut down first, so a crash-avoiding caller may skip
 * vphp_request_finish() — but finishing eagerly is still preferred, because
 * destructors and session writes then happen before the next request rather
 * than inside it. */
VPHP_API void vphp_thread_detach(void);

/* Adopt an engine that this process inherited through `fork()`.
 *
 * Call it in the child, once, before attaching a thread or serving anything. It re-records which
 * thread owns the engine and discards the per-lane state that belonged to the parent's in-flight
 * request.
 *
 * **Required when the child forks on a thread that is not the engine's own** -- a master that accepts
 * on one thread while another booted the engine, or a fork taken while a request is in flight.
 * Without it such a child cannot attach at all (`VPHP_THREAD_TAKEN`), and `vphp_thread_attach`
 * refuses with a message naming this function. A child forked *on* the engine's thread, which is the
 * arrangement `--serve` uses, inherits an identity that still matches, so the call is correct there
 * too and simply has nothing to repair.
 *
 * **NTS only.** A ZTS engine is refused with an explanation: the child inherits TSRM's thread table,
 * whose mutexes may be held by threads that do not exist in the child, and a ZTS engine does not need
 * fork in the first place because it already serves concurrent lanes in one process.
 *
 * Returns VPHP_OK, or VPHP_NO_ENGINE when nothing is running, or VPHP_STARTUP_FAILED in the parent
 * process, on a platform without `fork()`, or under ZTS. `vphp_last_error()` says which. */
VPHP_API int vphp_adopt_after_fork(void);

/* -------------------------------------------------------------------------
 * One request
 * ------------------------------------------------------------------------- */

/* Start a fresh request on this thread.
 *
 * Closes any request still open on the thread first, so a host whose previous
 * request failed to finish is not left executing inside it. Returns VPHP_OK or
 * VPHP_STARTUP_FAILED; on failure the caller must call vphp_request_finish()
 * anyway to tear the half-started request down.
 *
 * On success the caller may do in-request work (OPcache invalidation, metrics)
 * before vphp_request_execute(). */
VPHP_API int vphp_request_begin(const vphp_request_info *info);

/* Compile and run `filename` in the request vphp_request_begin() started.
 *
 * Leaves the request ACTIVE: the caller reads the response, then calls
 * vphp_request_finish(). Returns a vphp_outcome. */
VPHP_API int vphp_request_execute(const char *filename);

/* End the active request: destructors, extension RSHUTDOWNs, session writes
 * and the INI restore. Output produced here is discarded, exactly as php-fpm
 * discards output after fastcgi_finish_request().
 *
 * Returns 1 if a request was finished, 0 if none was active. */
VPHP_API int vphp_request_finish(void);

/* Begin + execute, for a host with nothing to interleave. */
VPHP_API int vphp_execute(const char *filename, const vphp_request_info *info);

/* Begin + execute with the request body pulled through `source`. Returns
 * VPHP_BODY_ERROR when the body fails; vphp_body_error_status() then carries
 * the HTTP status (413 / 408 / 502). */
VPHP_API int vphp_execute_streaming(const char *filename,
                                    const vphp_request_info *info,
                                    const vphp_body_source *source);

/* The HTTP status for the last VPHP_BODY_ERROR on this thread (413 too large,
 * 408 timed out, 502 read error), or 0 when none. */
VPHP_API int vphp_body_error_status(void);

/* -------------------------------------------------------------------------
 * Worker mode
 *
 * One PHP request, many HTTP requests. See volucer_php_module.h for the
 * contract the host sees; this section is the shim's half of it.
 * ------------------------------------------------------------------------- */

/* One HTTP request the host is handing to a resident worker lane. Mirrors
 * vm_worker_request in volucer_php_module.h, field for field — a name/value pair
 * with explicit lengths, and two arrays of them. */
typedef struct {
    const char *name;
    size_t name_len;
    const char *value;
    size_t value_len;
} vphp_pair;

typedef struct {
    const char *method;
    size_t method_len;
    const char *uri;
    size_t uri_len;
    const char *path;
    size_t path_len;
    const char *query;
    size_t query_len;
    const char *content_type;
    size_t content_type_len;
    const char *cookie;
    size_t cookie_len;
    const char *body;
    size_t body_len;
    const vphp_pair *server;
    size_t server_count;
    const vphp_pair *headers;
    size_t header_count;
    unsigned long long ws_connection;
    int ws_kind;
    int ws_binary;
    int body_streamed;
} vphp_worker_request;

/* One response a worker lane produced. `headers` is an array of pairs, in the
 * order the script produced them, with repeats preserved: two Set-Cookie headers
 * are a normal response and a map would keep one. */
typedef struct {
    int status;
    const vphp_pair *headers;
    size_t header_count;
    const char *body;
    size_t body_len;
} vphp_worker_response;

/* The host's side of the exchange. Both callbacks are required; the streaming
 * callbacks are optional and only called when a host fills them. */
typedef struct {
    int (*take_request)(vphp_worker_request *out, void *context);
    void (*send_response)(const vphp_worker_response *response, void *context);
    void *context;
    /* 1 chunk of at most `max` bytes, 0 end, -2 too large, -3 timed out, -1
     * error; valid until the next read_body / send_response / end_response on
     * this lane. */
    int (*read_body)(const char **data, size_t *len, size_t max, void *context);
    /* 1 streamed, 0 host buffers the body, negative on error. */
    int (*open_response)(int status, const vphp_pair *headers, size_t header_count,
                         void *context);
    /* 1 written, 0 receiver gone, negative on error. */
    int (*write_response_chunk)(const char *data, size_t len, void *context);
    /* Called once after open_response(); complete = 0 truncates. */
    void (*end_response)(int complete, void *context);
} vphp_worker_ops;

/* Boot `entrypoint` once inside a resident request and run this lane's loop.
 *
 * Blocks until the script's while-loop ends. Returns a vphp_outcome. */
VPHP_API int vphp_worker_run(const char *entrypoint, const vphp_worker_ops *ops);

/* Whether vphp_worker_run() can be used in this build. */
VPHP_API int vphp_worker_supported(void);

/* -------------------------------------------------------------------------
 * Response capture
 *
 * Everything below is valid from the moment vphp_request_execute() returns
 * until the next vphp_request_begin() on the same thread. The Rust side copies
 * immediately, so no ownership crosses the boundary.
 * ------------------------------------------------------------------------- */

/* 1 if the engine ran on this thread at all. */
VPHP_API int vphp_response_valid(void);

VPHP_API const char *vphp_response_body(size_t *out_len);
VPHP_API int vphp_response_status(void);

VPHP_API size_t vphp_response_header_count(void);

/* Fetch one captured response header by index. Returns 1 on success, 0 for an
 * out-of-range index. Names and values are not NUL-terminated; use the
 * lengths. */
VPHP_API int vphp_response_header(size_t index,
                                  const char **name, size_t *name_len,
                                  const char **value, size_t *value_len);

/* PHP's own error-log lines produced during this request, newline-joined, plus
 * the number of fatal-level messages seen. Empty when nothing was logged.
 * Lets a host surface a warning that did not change the status. */
VPHP_API const char *vphp_request_log(size_t *out_len);
VPHP_API int vphp_request_had_fatal(void);

/* What PHP reported OUTSIDE any request: module startup, a shared extension that
 * would not load, and module shutdown. Newline-joined, "". When empty.
 *
 * # Why this is separate from vphp_request_log
 *
 * A startup failure has no request to belong to, and before this existed it had
 * nowhere to go at all. PHP's compiled-in defaults display such a message
 * instead of logging it, and "display" for a SAPI means `ub_write` — the
 * response buffer. Measured on a real 8.4 extension under an 8.5 engine: the
 * module-API mismatch was captured into the *next request's body* as HTML.
 *
 * This SAPI therefore seeds `log_errors=1` and `display_startup_errors=0`
 * before module startup (see VPHP_INI_DEFAULTS in volucer_php.c), which routes
 * the line here instead. It accumulates for the process and is never cleared by
 * a request, so a host can report "this engine never loaded the extension you
 * declared" at any point. */
VPHP_API const char *vphp_lifecycle_log(size_t *out_len);

/* What the ENGINE did: one line per lifecycle event, newline-joined, never
 * cleared, "" before the first start.
 *
 *   started php 8.5.13, module api 20250925, zts, 60 modules loaded
 *   declared extension did not load: bz2
 *   stopped php 8.5.13, 60 modules shut down
 *
 * # Why this is separate from vphp_lifecycle_log
 *
 * That one is what PHP *reported*; this is the boundary. After a shutdown PHP's
 * messages are all that is left, and they say nothing when the stop went well --
 * so "no news" and "the stop never ran" look identical. This is the record that
 * tells them apart, and it is where a supervisor finds out that a stop completed
 * but a module bailed out on the way (in which case the modules after it never
 * ran).
 *
 * Never forwarded to the log sink: the sink belongs to PHP's error stream. A host
 * that wants these lines in its own log reads them with vphp_lifecycle_report. */
VPHP_API const char *vphp_lifecycle_report(size_t *out_len);

/* The names the host declared with `extension=` that the engine did NOT
 * register, one per line, ""-terminated when every one of them loaded.
 *
 * Empty in the ordinary case, including when the host declared none.
 *
 * # Why this exists
 *
 * A start that "succeeds" while an extension quietly did not load is the worst
 * shape of this failure: the engine is running, requests are served, and the
 * application dies later on a missing function. The lifecycle log has PHP's own
 * explanation, but it is text PHP owns; `module_registry` is the authoritative
 * answer and it is a hash lookup.
 *
 * `zend_extension=` is deliberately not checked — a Zend extension registers
 * under its declared name (`Zend OPcache`), not its file name, so comparing the
 * ini value with the registry would report a false miss for a good
 * configuration.
 *
 * Only usable after a successful start, because the registry does not exist
 * before one. */
VPHP_API const char *vphp_missing_extensions(size_t *out_len);

#ifdef __cplusplus
}
#endif

#endif /* VOLUCER_PHP_H */
