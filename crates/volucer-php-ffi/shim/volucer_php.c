/*
 * volucer_php.c -- PHP embed SAPI shim for the Volucer language plugin.
 *
 * One PHP engine per process. N execution threads. Requests are isolated
 * php-fpm style: every request is a full php_request_startup() -> script ->
 * php_request_shutdown() cycle on the thread that serves it.
 *
 * The whole reason this file is C rather than Rust is the bailout boundary.
 * PHP reports OOM, resource limits and most fatal errors by longjmp-ing through
 * a JMP_BUF that the ENGINE stores in EG(bailout). A longjmp that unwinds a
 * Rust frame skips whatever drop bookkeeping Rust had pending and leaves the
 * frame's invariants broken. So every PHP call that can bail out is made here,
 * inside frames that are pure C, and Rust only ever sees an integer outcome.
 *
 * This file deliberately does not reuse sapi/embed/php_embed.c. That SAPI
 * exists to run one script and exit; it starts a request during
 * php_embed_init() and sets SG(headers_sent) = 1 because it writes to stdout.
 * We want neither, and copying its init sequence minus those two lines is less
 * work than undoing them afterwards.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <setjmp.h>
#include <limits.h>

#ifdef _MSC_VER
/* MSVC has no POSIX strtok_r; strtok_s has the same 3-argument semantics. */
static char *vphp_strtok_r(char *str, const char *delim, char **saveptr) {
    return strtok_s(str, delim, saveptr);
}
#define strtok_r vphp_strtok_r
#endif

#include "sapi/embed/php_embed.h"
#include "main/php.h"
#include "main/SAPI.h"
#include "main/php_main.h"
#include "main/php_variables.h"
#include "main/php_output.h"
#include "main/php_ini.h"
/* php_call_shutdown_functions() and php_free_shutdown_functions(). Declared here rather than in
 * main/php_main.h, and C23 no longer accepts calling an undeclared function, so the include is
 * required rather than tidy — found building against GCC 15. */
#include "ext/standard/basic_functions.h"
#include "Zend/zend.h"
#include "Zend/zend_ini.h"
#include "Zend/zend_execute.h"
#include "Zend/zend_exceptions.h"
#include "Zend/zend_globals.h"
#include "Zend/zend_llist.h"
#include "Zend/zend_stream.h"
#include "Zend/zend_signal.h"
#include "ext/standard/dl.h"
#include "ext/standard/dl_arginfo.h"

#include "volucer_php.h"

/*
 * PHP 8.3.36 / 8.4.27 / 8.5.12 changed memory-limit handling (CVE-2026-109618,
 * CVE-2026-109619): instead of bailing out immediately the error is DELAYED and
 * reported later, and while the delayed state is set zend_call_function()
 * refuses every callback -- including the shutdown functions and output-buffer
 * handlers this file runs before capturing a response. php_request_shutdown()
 * normally clears it; because we run those phases ourselves, we must clear it
 * the same way, or a single OOM silently swallows every shutdown function for
 * the rest of the request.
 */
#if PHP_VERSION_ID >= 80512 \
    || (PHP_VERSION_ID >= 80427 && PHP_VERSION_ID < 80500) \
    || (PHP_VERSION_ID >= 80336 && PHP_VERSION_ID < 80400)
#  define VPHP_HAS_DELAYED_OOM 1
#endif

/* Per-thread storage. Under ZTS this must be real TLS: each PHP execution
 * thread has its own capture buffers and its own request pointers. */
ZEND_TLS char *g_output;
ZEND_TLS size_t g_output_len;
ZEND_TLS size_t g_output_cap;

ZEND_TLS char *g_headers;
ZEND_TLS size_t g_headers_len;
ZEND_TLS size_t g_headers_cap;

/* One captured response header: byte offsets into g_headers. Offsets rather
 * than pointers because g_headers reallocs while the capture runs. */
typedef struct {
    size_t name_off;
    size_t name_len;
    size_t value_off;
    size_t value_len;
} vphp_header_span;

ZEND_TLS vphp_header_span *g_spans;
ZEND_TLS size_t g_span_count;
ZEND_TLS size_t g_span_cap;

ZEND_TLS int g_status;
ZEND_TLS int g_fatal_seen;
ZEND_TLS int g_request_active;
ZEND_TLS int g_attached;
/* Set before php_request_startup(); read by the superglobal construction that
 * happens inside it. Must outlive vphp_request_finish() because
 * sapi_deactivate() drains an unread body through read_post. */
ZEND_TLS const char *g_body;
ZEND_TLS size_t g_body_len;
ZEND_TLS size_t g_body_pos;
ZEND_TLS const char *g_cookie;

/* PHP's error-log lines for the current request. */
ZEND_TLS char *g_log;
ZEND_TLS size_t g_log_len;
ZEND_TLS size_t g_log_cap;

/* Set when an exit()'s unwind object is freed on this thread. See the exit
 * observer below. */
ZEND_TLS int g_exit_unwound;

/* The $_SERVER arrays of the request being set up. Borrowed from the caller and
 * kept until vphp_request_finish(), because PHP calls
 * register_server_variables() during php_request_startup() and may register
 * them again lazily (auto_globals_jit) at any point in the request. */
ZEND_TLS const char *const *g_server_keys;
ZEND_TLS const char *const *g_server_vals;
ZEND_TLS size_t g_server_count;

/* ---------------------------------------------------------------- process */

static int g_engine_running;
/* 1 on the thread that called vphp_engine_start(). That thread stays registered
 * with TSRM for the life of the engine, because php_module_shutdown() runs every
 * module's MSHUTDOWN, and those read thread-local globals (ASSERTG, for one).
 * Freeing the engine thread's globals before module shutdown segfaults in the
 * first module that touches its own globals. */
ZEND_TLS int g_engine_thread;
static vphp_log_sink g_log_sink;
static char g_last_error[512];

/* php.ini lines for the next engine start. PHP holds the pointer for the life
 * of the process, so this has to outlive the call. */
#define VPHP_INI_MAX 16384
static char g_ini[VPHP_INI_MAX];
static size_t g_ini_len;

/* A stable non-NULL sentinel for SG(server_context).
 *
 * sapi_activate() only reads and parses the request body into $_POST when
 * SG(server_context) is non-NULL -- that is the gate cli_server and cgi use to
 * tell a real request from a CLI invocation. Our callbacks key off the
 * thread-local body pointer instead, so any stable address will do. */
static int g_server_context_marker;

/* Serialises writes to the engine's shared INI table.
 *
 * zend_alter_ini_entry_chars() edits the process-global ini_directives hash. PHP keeps the
 * *modification stack* per thread, which makes a per-request override look thread-safe, but the hash
 * entry it mutates is not — two threads changing the same directive concurrently corrupt it. That
 * was measured as a SIGSEGV with four concurrent requests, on a suite that passes serially.
 *
 * Only the write is inside the lock, and only requests that carry a deadline take it, so a host
 * without timeouts never touches it. */
#if defined(_WIN32)
#  include <windows.h>
static SRWLOCK g_ini_lock = SRWLOCK_INIT;
static void vphp_lock_ini(void)   { AcquireSRWLockExclusive(&g_ini_lock); }
static void vphp_unlock_ini(void) { ReleaseSRWLockExclusive(&g_ini_lock); }
static SRWLOCK g_engine_lock = SRWLOCK_INIT;
static void vphp_lock_engine(void)   { AcquireSRWLockExclusive(&g_engine_lock); }
static void vphp_unlock_engine(void) { ReleaseSRWLockExclusive(&g_engine_lock); }
#else
#  include <pthread.h>
static pthread_mutex_t g_ini_lock = PTHREAD_MUTEX_INITIALIZER;
static void vphp_lock_ini(void)   { pthread_mutex_lock(&g_ini_lock); }
static void vphp_unlock_ini(void) { pthread_mutex_unlock(&g_ini_lock); }
static pthread_mutex_t g_engine_lock = PTHREAD_MUTEX_INITIALIZER;
static void vphp_lock_engine(void)   { pthread_mutex_lock(&g_engine_lock); }
static void vphp_unlock_engine(void) { pthread_mutex_unlock(&g_engine_lock); }
#endif

static void set_last_error(const char *what) {
    snprintf(g_last_error, sizeof(g_last_error), "%s", what ? what : "unknown");
}

/* ------------------------------------------------------------- SAPI hooks */

/* PHP calls this for every byte a script produces (echo, print, templates).
 * Buffering the whole response is right for now: it lets the host set
 * Content-Length, and it costs one memcpy per chunk. Streaming belongs in a
 * separate SAPI variant rather than complicating this path. */
static size_t vphp_ub_write(const char *str, size_t len) {
    if (len == 0) {
        return 0;
    }
    if (g_output_len + len > g_output_cap) {
        size_t cap = g_output_cap ? g_output_cap : 8192;
        while (cap < g_output_len + len) {
            if (cap > SIZE_MAX / 2) {
                return 0;
            }
            cap *= 2;
        }
        char *grown = realloc(g_output, cap);
        if (!grown) {
            return 0;
        }
        g_output = grown;
        g_output_cap = cap;
    }
    memcpy(g_output + g_output_len, str, len);
    g_output_len += len;
    return len;
}

static void vphp_flush(void *server_context) {
    (void)server_context;
    /* Nothing to flush: the response is delivered in one piece at the end. */
}

/* Headers are captured out of SG(sapi_headers) after the script runs, so there
 * is nothing to do when PHP offers them here. */
static int vphp_send_headers(sapi_headers_struct *sapi_headers) {
    (void)sapi_headers;
    return SAPI_HEADER_SENT_SUCCESSFULLY;
}

static size_t vphp_read_post(char *buffer, size_t count) {
    if (!g_body || g_body_pos >= g_body_len) {
        return 0;
    }
    size_t remaining = g_body_len - g_body_pos;
    size_t take = remaining < count ? remaining : count;
    memcpy(buffer, g_body + g_body_pos, take);
    g_body_pos += take;
    return take;
}

static char *vphp_read_cookies(void) {
    return (char *)g_cookie;
}

static void vphp_register_server_variables(zval *track_vars_array) {
    /* Read straight from the caller's arrays rather than a copy: the array
     * belongs to the request, and a request can carry hundreds of headers.
     * There is deliberately no fixed cap -- a cap silently drops whatever
     * overflows, and the overflow is where a tenant's own variables live. */
    for (size_t i = 0; i < g_server_count; i++) {
        php_register_variable_safe(
            (char *)g_server_keys[i],
            (char *)g_server_vals[i],
            strlen(g_server_vals[i]),
            track_vars_array);
    }
}

/* PHP error-log lines (the `log_errors=On` path with no `error_log` file).
 * Must not call back into PHP and must not unwind. */
static void vphp_log_message(const char *message, int syslog_type_int) {
    (void)syslog_type_int;
    if (!message) {
        return;
    }
    if (g_log_sink) {
        g_log_sink(message, strlen(message));
    }
    size_t len = strlen(message);
    if (g_log_len + len + 2 > g_log_cap) {
        size_t cap = g_log_cap ? g_log_cap : 512;
        while (cap < g_log_len + len + 2) {
            if (cap > SIZE_MAX / 2) {
                return;
            }
            cap *= 2;
        }
        char *grown = realloc(g_log, cap);
        if (!grown) {
            return;
        }
        g_log = grown;
        g_log_cap = cap;
    }
    memcpy(g_log + g_log_len, message, len);
    g_log_len += len;
    g_log[g_log_len++] = '\n';
}

/* dl(): load an extension at run time.
 *
 * php_module_startup() registers `additional_functions` from the SAPI struct at
 * MINIT, so this is the only hook that can add a global function -- the
 * standard extension's own registration does not include dl() unless PHP was
 * built for a shared module build. The embed SAPI installs exactly this table,
 * and a server needs it for the same reason: extensions may be loaded after
 * startup, per request, from an ini setting or an explicit dl() call.
 *
 * Whether the loaded object can actually resolve PHP's symbols is a property of
 * how the host was linked, not of this table: a static host must be linked with
 * --export-dynamic (-rdynamic) so that libdl can find the zend_ and php_
 * symbols in the executable's dynamic symbol table. build.rs emits that on
 * Unix. */
static const zend_function_entry vphp_additional_functions[] = {
    ZEND_FE(dl, arginfo_dl)
    ZEND_FE_END
};

/* The SAPI `startup` hook: one argument, returning `int`.
 *
 * `php_module_startup` itself takes two (`sapi_module_struct *`, `zend_module_entry *`) and returns
 * `zend_result`, so storing it directly in this field was a pointer-type mismatch — legal in C17,
 * rejected in C23, and rejected by any compiler given `-Wincompatible-pointer-types`. The field is
 * invoked as `sf->startup(sf)`, so the second argument is always NULL here; PHP's own embed SAPI
 * (`sapi/embed/php_embed.c:php_embed_startup`) wraps it exactly this way. */
static int vphp_module_startup(sapi_module_struct *sapi_module) {
    return php_module_startup(sapi_module, NULL);
}

/* Our own SAPI identity, rather than php_embed_module.
 *
 * sapi_startup() copies this struct into sapi_module and NULLs ini_entries on
 * the original, and php_module_startup() copies it again -- so ini_entries set
 * between the two calls is what reaches php_init_config(). That is the whole
 * reason for not reusing the embed module: it hard-codes
 * output_buffering=0 and implicit_flush=1, and those are the wrong defaults
 * for a server that buffers whole responses. */
static sapi_module_struct g_sapi_module = {
    "volucer",                     /* name */
    "Volucer PHP Runtime",         /* pretty_name */
    vphp_module_startup,           /* startup: the standard module boot, one argument */
    php_module_shutdown_wrapper,   /* shutdown */
    NULL,                          /* activate */
    NULL,                          /* deactivate */
    vphp_ub_write,                 /* ub_write */
    vphp_flush,                    /* flush */
    NULL,                          /* get_stat */
    NULL,                          /* getenv */
    php_error,                     /* sapi_error */
    NULL,                          /* header_handler */
    vphp_send_headers,             /* send_headers */
    NULL,                          /* send_header */
    vphp_read_post,                /* read_post */
    vphp_read_cookies,             /* read_cookies */
    vphp_register_server_variables,/* register_server_variables */
    vphp_log_message,              /* log_message */
    NULL,                          /* get_request_time */
    NULL,                          /* terminate_process */
    NULL,                          /* php_ini_path_override */
    NULL,                          /* default_post_reader */
    NULL,                          /* treat_data */
    NULL,                          /* executable_location */
    0,                             /* php_ini_ignore */
    0,                             /* php_ini_ignore_cwd */
    NULL,                          /* get_fd */
    NULL,                          /* force_http_10 */
    NULL,                          /* get_target_uid */
    NULL,                          /* get_target_gid */
    NULL,                          /* input_filter */
    NULL,                          /* ini_defaults */
    1,                             /* phpinfo_as_text */
    NULL,                          /* ini_entries: filled before startup */
    vphp_additional_functions,     /* additional_functions */
    NULL,                          /* input_filter_init */
    NULL                           /* pre_request_init */
};

/* -------------------------------------------------------- response capture */

static void headers_append(const char *data, size_t len) {
    while (g_headers_len + len > g_headers_cap) {
        size_t cap = g_headers_cap ? g_headers_cap * 2 : 1024;
        if (cap < g_headers_len + len) {
            cap = g_headers_len + len;
        }
        char *grown = realloc(g_headers, cap);
        if (!grown) {
            return;
        }
        g_headers = grown;
        g_headers_cap = cap;
    }
    memcpy(g_headers + g_headers_len, data, len);
    g_headers_len += len;
}

static void capture_header(const char *name, size_t name_len,
                           const char *value, size_t value_len) {
    if (g_span_count == g_span_cap) {
        size_t cap = g_span_cap ? g_span_cap * 2 : 16;
        vphp_header_span *grown = realloc(g_spans, cap * sizeof(*grown));
        if (!grown) {
            return;
        }
        g_spans = grown;
        g_span_cap = cap;
    }
    vphp_header_span *s = &g_spans[g_span_count];
    s->name_off = g_headers_len;
    s->name_len = name_len;
    headers_append(name, name_len);
    s->value_off = g_headers_len;
    s->value_len = value_len;
    headers_append(value, value_len);
    /* headers_append fails silently on OOM. Commit the span only if both
     * appends really landed, so a span can never claim bytes the buffer does
     * not hold -- the Rust side trusts these lengths. */
    if (g_headers_len == s->name_off + name_len + value_len) {
        g_span_count++;
    }
}

/* Split one stored "Name: Value" line. A line with no colon is dropped: it
 * cannot become an HTTP header. Returns 1 if it was Content-Type. */
static int capture_header_line(const char *line, size_t len) {
    const char *colon = memchr(line, ':', len);
    if (!colon) {
        return 0;
    }
    size_t name_len = (size_t)(colon - line);
    const char *value = colon + 1;
    size_t value_len = len - name_len - 1;
    while (value_len > 0 && (*value == ' ' || *value == '\t')) {
        value++;
        value_len--;
    }
    capture_header(line, name_len, value, value_len);
    return name_len == 12 && strncasecmp(line, "Content-Type", 12) == 0;
}

/* Must run while the request is still active: SG(sapi_headers) is request
 * state. */
static void capture_response_headers(void) {
    g_headers_len = 0;
    g_span_count = 0;
    int have_content_type = 0;

    zend_llist_position pos;
    sapi_header_struct *h =
        zend_llist_get_first_ex(&SG(sapi_headers).headers, &pos);
    while (h) {
        if (capture_header_line(h->header, h->header_len)) {
            have_content_type = 1;
        }
        h = zend_llist_get_next_ex(&SG(sapi_headers).headers, &pos);
    }

    /* Because output goes straight through ub_write, sapi_send_headers() never
     * runs, so the default Content-Type is never added to the list. Synthesize
     * it rather than returning a response with no content type at all.
     *
     * A Content-Type the script set explicitly is kept verbatim, charset
     * included -- PHP stores exactly what header() was given. Only the
     * synthesized fallback gets PHP's default charset appended, which is what
     * PHP itself would do. */
    if (!have_content_type) {
        if (SG(sapi_headers).mimetype) {
            capture_header("Content-Type", 12, SG(sapi_headers).mimetype,
                           strlen(SG(sapi_headers).mimetype));
        } else {
            const char *mime = SG(default_mimetype) ? SG(default_mimetype)
                                                    : "text/html";
            const char *charset = SG(default_charset);
            /* sapi_send_headers() would only add the charset for a textual
             * type; matching that avoids inventing "image/png;charset=UTF-8". */
            int textual = strncmp(mime, "text/", 5) == 0;
            char buf[256];
            int n = (textual && charset && *charset)
                        ? snprintf(buf, sizeof(buf), "%s;charset=%s", mime, charset)
                        : snprintf(buf, sizeof(buf), "%s", mime);
            if (n > 0 && (size_t)n < sizeof(buf)) {
                capture_header("Content-Type", 12, buf, (size_t)n);
            }
        }
    }
}

/* ------------------------------------------------------------ bailout state */

/* Did the engine bail out? _zend_bailout() sets CG(unclean_shutdown) = 1
 * immediately before its longjmp, unconditionally and no matter which zend_try
 * catches it, and nothing else in the engine sets that flag.
 *
 * This is the signal the SETJMP below cannot provide. php_execute_script()
 * wraps compile+execute in its own zend_try/zend_end_try, and zend_end_try
 * does NOT re-raise -- it restores EG(bailout) and falls through -- so a bailout
 * raised inside the script never reaches our frame at all. Our SETJMP only
 * ever fires for a bailout raised outside php_execute_script.
 *
 * PG(last_error_type) covers the fatals that go through zend_error(), but a
 * bare zend_bailout() from a C extension, a resource limit or OPcache sets no
 * error type. Without the flag such a request returned a clean 200 carrying a
 * truncated body. */
#define bailout_reset()    (CG(unclean_shutdown) = 0)
#define bailout_observed() (CG(unclean_shutdown) != 0)

/* A request bails out in three independent phases, which are handled in
 * sequence: the script, the shutdown functions, then the final output-buffer
 * flush. Each phase can end in exit() or in a real bailout, and the flag is
 * sticky, so a real bailout in a later phase would otherwise be invisible
 * behind an exit() in an earlier one. Each phase therefore clears the flag on
 * entry and OR-s the previous value back in on exit. */
#define BAILOUT_NONE    0
#define BAILOUT_EXIT    1
#define BAILOUT_GENUINE 2

static int bailout_span_begin(int state) {
    int saved = CG(unclean_shutdown) ? 1 : 0;
    if (state != BAILOUT_GENUINE) {
        CG(unclean_shutdown) = 0;
    }
    g_exit_unwound = 0;
    return saved;
}

static int bailout_span_end(int state, int saved) {
    if (state != BAILOUT_GENUINE && CG(unclean_shutdown)) {
        state = g_exit_unwound ? BAILOUT_EXIT : BAILOUT_GENUINE;
    }
    if (saved) {
        CG(unclean_shutdown) = 1;
    }
    return state;
}

/* ------------------------------------------------------- exit() observation */

/* PHP 8 implements exit()/die() by throwing an internal "unwind exit"
 * pseudo-exception. Inside a normal call stack it unwinds cleanly. When the
 * engine invokes a userland callback that has NO calling frame -- a
 * set_exception_handler() handler, a register_shutdown_function() callback, an
 * output-buffer callback run while buffers are flushed -- zend_call_function()
 * hands the pending exit to zend_throw_exception_internal(NULL), which frees it
 * and calls zend_bailout().
 *
 * Stock PHP absorbs that bailout and sends the response. We cannot, because a
 * bare zend_bailout() truncates the body and must become a 500 -- and after the
 * jump both cases look identical. So the distinction is recorded at the only
 * moment it exists: when the unwind-exit object is freed.
 *
 * The class entry is process-global and unregistered, reachable only through an
 * instance. One probe instance at init finds it; its default_object_handlers is
 * then pointed at a copy of itself whose free_obj sets the flag first. Every
 * later unwind exit is created with that table. */
static zend_object_handlers g_exit_handlers;
static zend_object_free_obj_t g_exit_orig_free;

static void exit_free_obj(zend_object *object) {
    /* Only the free that immediately precedes a frameless bailout counts:
     *   - zend_throw_exception_internal(NULL) frees with no execute frame and
     *     before the jump (the flag is still clear);
     *   - an exit swallowed inside a frame is freed with a frame live and the
     *     script continues, so it must not vouch for a later bailout;
     *   - an exit still pending when a REAL bailout jumps is freed afterwards,
     *     by which point the flag is already set. */
    if (!EG(current_execute_data) && !CG(unclean_shutdown)) {
        g_exit_unwound = 1;
    }
    g_exit_orig_free(object);
}

/* Needs a live object store, so this runs after module startup. */
static void install_exit_observer(void) {
    zend_object *probe = zend_create_unwind_exit();
    if (!probe) {
        return;
    }
    zend_class_entry *ce = probe->ce;
    const zend_object_handlers *orig = ce->default_object_handlers;
    if (orig && orig->free_obj && orig != &g_exit_handlers) {
        memcpy(&g_exit_handlers, orig, sizeof(g_exit_handlers));
        g_exit_orig_free = orig->free_obj;
        g_exit_handlers.free_obj = exit_free_obj;
        ce->default_object_handlers = &g_exit_handlers;
    }
    OBJ_RELEASE(probe);
}

/* ------------------------------------------------------------ engine start */

VPHP_API void vphp_set_log_sink(vphp_log_sink sink) {
    g_log_sink = sink;
}

VPHP_API int vphp_set_ini_entries(const char *ini) {
    if (g_engine_running) {
        set_last_error("vphp_set_ini_entries called after the engine started");
        return -1;
    }
    if (!ini) {
        g_ini_len = 0;
        g_ini[0] = '\0';
        return 0;
    }
    size_t len = strlen(ini);
    if (len + 1 > sizeof(g_ini)) {
        set_last_error("php.ini override is too large");
        return -1;
    }
    memcpy(g_ini, ini, len);
    g_ini[len] = '\0';
    g_ini_len = len;
    return 0;
}

VPHP_API const char *vphp_last_error(void) {
    return g_last_error;
}

VPHP_API const char *vphp_version(void) {
    return PHP_VERSION;
}

VPHP_API int vphp_is_thread_safe(void) {
#ifdef ZTS
    return 1;
#else
    return 0;
#endif
}

VPHP_API int vphp_module_api(void) {
    return ZEND_MODULE_API_NO;
}

/*
 * The startup sequence, in the order the engine requires it:
 *
 *   php_tsrm_startup()   TSRM must exist before any PHP global is touched.
 *   zend_signal_startup() install PHP's signal handlers. On PHP 8.5 these
 *                        already tolerate delivery to a thread that never ran
 *                        PHP (`tsrm_is_managed_thread()` guard in
 *                        zend_signal_handler_defer), so unlike older engines
 *                        there is no need to neutralise them with --wrap.
 *   sapi_startup()       allocate SAPI globals and copy our module struct.
 *   ini_entries          set AFTER sapi_startup, which NULLs it on the
 *                        original, and BEFORE module startup, which copies it
 *                        again into sapi_module where php_init_config() reads
 *                        it.
 *   module startup       MINIT for every built-in module, then the INI file.
 *
 * Note what is NOT here: php_embed_init()'s php_request_startup(). That call
 * leaves a request open that its owner must remember to close, which is the
 * origin of the "mark the initial request active" bookkeeping the embed SAPI
 * needs. A server has no use for it: the first request a thread runs is a real
 * one.
 */
static int engine_start_locked(void);

VPHP_API int vphp_engine_start(void) {
    /* Two threads calling this at once would each run php_module_startup() against the same
     * process-global module registry, SAPI struct and allocator. Measured as a SIGSEGV inside
     * zend_hash_find_bucket. A host cannot be expected to serialise this itself — "start the engine"
     * is a process-wide operation, so the exclusion belongs here rather than in every caller. */
    vphp_lock_engine();
    int rc = engine_start_locked();
    vphp_unlock_engine();
    return rc;
}

static int engine_start_locked(void) {
    if (g_engine_running) {
        /* The engine is already live. Reporting success would hand out two `Engine` values that
         * both think they own the process-global state -- the module registry, the SAPI struct, the
         * signal handlers -- and the second `stop()` would shut down modules the first is still
         * using. One engine per process is the contract, so say so. */
        set_last_error("a PHP engine is already running in this process");
        return -1;
    }
    g_last_error[0] = '\0';

#ifdef ZTS
    /* TSRM must exist before any PHP global is touched, and it must be started
     * on the thread that will own the engine. This call also registers the
     * calling thread, which is why that thread has to stay registered until
     * vphp_engine_stop(): php_module_shutdown() runs every module's MSHUTDOWN,
     * and those read thread-local globals. */
    if (!php_tsrm_startup()) {
        set_last_error("php_tsrm_startup() failed");
        return -1;
    }
#endif

    zend_signal_startup();

    sapi_startup(&g_sapi_module);

    if (g_ini_len > 0) {
        /* PHP requires every line to end with a newline. */
        if (g_ini[g_ini_len - 1] != '\n') {
            if (g_ini_len + 2 > sizeof(g_ini)) {
                set_last_error("php.ini override is too large");
                return -1;
            }
            g_ini[g_ini_len++] = '\n';
            g_ini[g_ini_len] = '\0';
        }
        g_sapi_module.ini_entries = g_ini;
    }

    /* The one call whose failure leaves a half-initialised engine behind, and
     * the one place a startup bailout would otherwise escape into Rust. */
    zend_result rc = FAILURE;
    zend_first_try {
        rc = php_module_startup(&g_sapi_module, NULL);
    } zend_catch {
        set_last_error("a bailout occurred during PHP module startup");
        rc = FAILURE;
    } zend_end_try();

    if (rc != SUCCESS) {
        if (g_last_error[0] == '\0') {
            set_last_error("php_module_startup() failed; check the extension "
                           "directory and php.ini for a version mismatch");
        }
        return -1;
    }

    SG(options) |= SAPI_OPTION_NO_CHDIR;

    g_engine_running = 1;
    g_engine_thread = 1;
    g_attached = 1;

    /* install_exit_observer() needs an object store, and an object store only
     * exists inside an active request: zend_create_unwind_exit() allocates an
     * object, which writes into EG(objects_store). Calling it with no request
     * live segfaults in zend_objects_store_put().
     *
     * That is the real reason the stock embed SAPI starts a request during
     * php_embed_init(), and why ePHPm has to remember to close that leftover
     * request later. Rather than inherit that bookkeeping, one temporary
     * request is started here, used, and closed -- the engine is idle and
     * single-threaded at this point, so nothing can observe it. */
    zend_try {
        if (php_request_startup() == SUCCESS) {
            install_exit_observer();
            SG(server_context) = NULL;
            php_request_shutdown(NULL);
        }
    } zend_catch {
        /* Without the observer, an exit() from a frameless callback is reported
         * as a bailout: a 500 instead of the response the script produced. */
    } zend_end_try();

    return VPHP_OK;
}

VPHP_API void vphp_engine_stop(void) {
    if (!g_engine_running) {
        return;
    }
    /* A request still open on this thread must be closed before the modules
     * go away, or its destructors run against freed module state. */
    if (g_request_active) {
        zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
        g_request_active = 0;
    }
    zend_try { php_module_shutdown(); } zend_catch { } zend_end_try();
    zend_try { sapi_shutdown(); } zend_catch { } zend_end_try();
#ifdef ZTS
    /* tsrm_shutdown() is deliberately not called: it frees the TSRM tables
     * that per-thread destructors still reference while threads retire, and a
     * process that has stopped the engine is about to exit anyway. */
#endif
    g_engine_running = 0;
}

/* ------------------------------------------------------------ thread state */

VPHP_API int vphp_thread_attach(void) {
    if (!g_engine_running) {
        return VPHP_NO_ENGINE;
    }
    if (g_attached) {
        return VPHP_OK;
    }
    /* The engine thread was registered by php_tsrm_startup(); calling
     * ts_resource() again is harmless but redundant. */
    if (g_engine_thread) {
        g_attached = 1;
        return VPHP_OK;
    }
#ifdef ZTS
    /* Idempotent: a thread that is already registered gets its existing slot.
     * This is the call that gives the thread its own EG()/PG()/SG() copies. */
    ts_resource(0);
#endif
    g_attached = 1;
    return VPHP_OK;
}

VPHP_API void vphp_thread_detach(void) {
    if (!g_attached) {
        return;
    }
    if (g_request_active) {
        zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
        g_request_active = 0;
    }

    /* The engine thread keeps its globals until vphp_engine_stop(). Freeing
     * them here would leave php_module_shutdown() running MSHUTDOWN handlers
     * against a TSRM slot that no longer exists. */
    if (g_engine_thread) {
        return;
    }

    /* Since PHP 8.4 ts_free_thread() no longer destroys a thread's
     * EG(persistent_list), and the per-thread lists are only destroyed at
     * zend_shutdown() for the threads still registered then. A thread that
     * retires earlier -- every recycle -- would otherwise keep each persistent
     * socket open and its memory allocated for the life of the process: one
     * leaked connection per recycle until the process runs out of descriptors.
     * Destroy the list here, in reverse insertion order, on the owning thread
     * while the module globals are still alive. */
    {
        dtor_func_t plist_dtor = EG(persistent_list).pDestructor;
        zend_try {
            zend_hash_graceful_reverse_destroy(&EG(persistent_list));
        } zend_end_try();
        zend_hash_init(&EG(persistent_list), 8, NULL, plist_dtor, 1);
    }

    free(g_output);      g_output = NULL;      g_output_len = g_output_cap = 0;
    free(g_headers);     g_headers = NULL;     g_headers_len = g_headers_cap = 0;
    free(g_spans);       g_spans = NULL;       g_span_count = g_span_cap = 0;
    free(g_log);         g_log = NULL;         g_log_len = g_log_cap = 0;

#ifdef ZTS
    ts_free_thread();
#endif
    g_attached = 0;
}

/* -------------------------------------------------------------- request */

/* The `g_server_*` thread-locals are declared once, with the rest of the per-request state above.
 * Repeating the tentative definitions here was legal in C17 and is a hard error in C23 ("redefinition
 * of 'g_server_keys'"), which is how it was found — see the `-std=gnu17` note in build.rs. */

VPHP_API int vphp_request_begin(const vphp_request_info *info) {
    if (!g_engine_running) {
        return VPHP_NO_ENGINE;
    }
    if (!g_attached) {
        return VPHP_NOT_ATTACHED;
    }
    if (!info) {
        return VPHP_STARTUP_FAILED;
    }

    /* Close a request still open on this thread. Normally only a previous
     * failure leaves one, and starting a new request on top of it would run
     * the script against a half-torn-down executor. */
    if (g_request_active) {
        zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
        g_request_active = 0;
    }

    g_output_len = 0;
    g_headers_len = 0;
    g_span_count = 0;
    g_log_len = 0;
    g_status = 200;
    g_fatal_seen = 0;
    g_body_pos = 0;
    g_exit_unwound = 0;

    g_body = info->body;
    g_body_len = info->body ? info->body_len : 0;
    g_cookie = info->cookie;

    g_server_keys = info->server_keys;
    g_server_vals = info->server_vals;
    g_server_count = info->server_keys ? info->server_count : 0;

    /* SG(request_info) must be populated BEFORE php_request_startup():
     * startup builds $_GET/$_POST/$_SERVER/$_COOKIE/$_FILES from these fields
     * through the SAPI callbacks above. Setting them afterwards means the
     * superglobals are built from nothing and then have to be patched by hand,
     * which is how the old single-request reuse model corrupted PHP's global
     * tables. */
    SG(request_info).request_method = (char *)info->method;
    SG(request_info).request_uri = (char *)info->uri;
    SG(request_info).query_string = (char *)info->query_string;
    SG(request_info).content_type = info->content_type;
    SG(request_info).cookie_data = (char *)info->cookie;
    SG(request_info).content_length = (zend_long)g_body_len;
    SG(request_info).path_translated = (char *)info->path_translated;
    SG(request_info).proto_num = 1001; /* HTTP/1.1 */

    /* An HTTP request has no argv. PHP derives $argv from the query string
     * when argc is 0, which is exactly what php-fpm does. */
    SG(request_info).argc = 0;
    SG(request_info).argv = NULL;

    /* Only a request that actually carries a body may have PHP parse one.
     * Leaving the marker set on a bodyless request makes sapi_deactivate()
     * try to drain a body that does not exist. */
    SG(server_context) = info->content_type ? (void *)&g_server_context_marker : NULL;

    zend_result rc = FAILURE;
    zend_try {
        rc = php_request_startup();
    } zend_catch {
        rc = FAILURE;
    } zend_end_try();

    if (rc != SUCCESS) {
        /* A failed startup is a half-started request: php_request_startup()
         * caught a bailout somewhere inside it, most reachably while parsing a
         * body that exhausted memory_limit. Tear it down now. Reusing the
         * thread without shutdown leaves the executor, the heap and every
         * module that already activated in place for the next request to run on
         * top of, and on the current releases it also leaves EG(delayed_oom)
         * set, which makes zend_call_function() refuse every callback for every
         * later request on the thread. */
        zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
        g_request_active = 0;
        SG(server_context) = NULL;
        return VPHP_STARTUP_FAILED;
    }
    g_request_active = 1;

    SG(server_context) = NULL;

    /* php_request_startup() does not reset these on this path, so an explicit
     * status or a sent-headers flag from the previous request on this thread
     * leaks into this one -- a handler returning 200 would report the previous
     * request's 201, or a previous fatal's 500. */
    SG(sapi_headers).http_response_code = 200;
    SG(headers_sent) = 0;
    SG(request_info).no_headers = 0;

    /* Arm this thread's execution timer. Under ZEND_MAX_EXECUTION_TIMERS -- which this SDK has --
     * zend_set_timeout() uses a per-thread POSIX timer whose signal is delivered only to the owning
     * thread, so it is safe on a thread pool. A value of 0 disarms, matching PHP's own "no limit".
     *
     * The INI write below is NOT per-thread. zend_alter_ini_entry_chars() mutates the engine's
     * shared ini_directives hash; the modification *stack* is thread-local but the entry it edits
     * is process-global, so two threads doing it at once corrupt the hash. That was measured as a
     * SIGSEGV with four concurrent requests. The mutex serialises only this write -- a few hundred
     * nanoseconds, and only for requests that actually carry a deadline -- so it costs nothing on
     * the hot path that does not. */
    if (info->timeout_seconds > 0) {
        char buf[32];
        int n = snprintf(buf, sizeof(buf), "%ld", info->timeout_seconds);
        if (n > 0 && (size_t)n < sizeof(buf)) {
            vphp_lock_ini();
            zend_try {
                zend_string *key = zend_string_init(ZEND_STRL("max_execution_time"), 0);
                zend_alter_ini_entry_chars(key, buf, (size_t)n,
                                           ZEND_INI_USER, ZEND_INI_STAGE_RUNTIME);
                zend_string_release(key);
            } zend_end_try();
            vphp_unlock_ini();
        }
        zend_try {
            zend_set_timeout(info->timeout_seconds, 1);
        } zend_end_try();
    }

    return VPHP_OK;
}

/* Run one file, classifying how it ended.
 *
 * This is Zend/zend.c:zend_execute_script() copied out, for one reason: its
 * exception funnel hides the difference between exit() and completion.
 *
 * A top-level exit() reaches the engine as a pending unwind-exit pseudo
 * exception. zend_execute_script() then does:
 *
 *     zend_execute(op_array, retval);
 *     if (UNEXPECTED(EG(exception))) {
 *         if (user_exception_handler) zend_user_exception_handler();
 *         if (EG(exception)) ret = zend_exception_error(EG(exception), E_ERROR);
 *     }
 *
 * and zend_exception_error(), for an unwind exit, does nothing at all: its own
 * comment reads "We successfully unwound, nothing more to do"; it releases the
 * object, nulls EG(exception) and returns FAILURE. php_execute_script() then
 * runs its own identical funnel, which now has nothing to see. So both
 * "the script called exit()" and "the script ran to completion" arrive at every
 * caller as an ordinary return, and the exit observer cannot help either: the
 * funnel runs with no execute frame live, exactly like the frameless bailout
 * the observer was built for.
 *
 * Immediately after zend_execute() is the only place the distinction still
 * exists. Everything else here is upstream's, verbatim: the OPcache-backed
 * compile (zend_compile_file is the accelerator's hook, so a cached file costs
 * a hash lookup rather than a compile), the included_files bookkeeping that
 * stops a file the application also requires_once from being compiled twice,
 * the exception save/restore the engine performs there, and the op_array
 * teardown in its original order.
 *
 * The chdir to the script's directory is the one thing taken from
 * php_execute_script() instead, and it is skipped when the host asked for
 * SAPI_OPTION_NO_CHDIR.
 *
 * Returns a vphp_outcome value.
 */
static int run_script(const char *filename) {
    /* php_execute_script() chdirs to the primary script's directory and
     * restores the old one afterwards. Relative includes resolve against the
     * including script's own directory first, so this only matters for a bare
     * relative path handed to a filesystem call - but that is exactly what a
     * legacy front controller does. */
    char old_cwd[4096];
    old_cwd[0] = '\0';
    if (!(SG(options) & SAPI_OPTION_NO_CHDIR)) {
        php_ignore_value(VCWD_GETCWD(old_cwd, sizeof(old_cwd) - 1));
        VCWD_CHDIR_FILE(filename);
    }

    int result = VPHP_OK;

    zend_file_handle primary;
    zend_stream_init_filename(&primary, filename);

    zend_try {
        PG(during_request_startup) = 0;

        zend_op_array *op_array = zend_compile_file(&primary, ZEND_REQUIRE);
        if (primary.opened_path) {
            zend_hash_add_empty_element(&EG(included_files), primary.opened_path);
        }

        if (!op_array) {
            /* A compile failure raises E_COMPILE_ERROR (a bailout) for a missing
             * file, or leaves a pending ParseError for a syntax error. Report
             * the latter the way the engine would, so it reaches the log and
             * PG(last_error_type) instead of vanishing. */
            if (EG(exception)) {
                zend_try {
                    zend_exception_error(EG(exception), E_ERROR);
                } zend_end_try();
            }
            result = VPHP_BAILOUT;
        } else {
            zend_execute(op_array, NULL);
#if PHP_VERSION_ID < 80600
            /* PHP 8.6 removed zend_exception_save()/restore() and the
             * EG(prev_exception) slot they used. On 8.5 the call is kept
             * verbatim so this loop stays behaviourally identical to the
             * engine's own. */
            zend_exception_restore();
#endif

            /* The whole reason this function is not a call to
             * zend_execute_script(). */
            if (UNEXPECTED(EG(exception))) {
                if (zend_is_unwind_exit(EG(exception))) {
                    /* exit()/die(). Clear it so nothing downstream -
                     * php_request_shutdown() included - sees a stranded
                     * exception, and report it as what it is. */
                    zend_clear_exception();
                    result = VPHP_EXIT;
                } else {
                    if (Z_TYPE(EG(user_exception_handler)) != IS_UNDEF) {
                        zend_user_exception_handler();
                    }
                    if (EG(exception)) {
                        /* Reports the uncaught Throwable as a fatal and clears
                         * it, exactly as the engine's own loop does. */
                        zend_try {
                            zend_exception_error(EG(exception), E_ERROR);
                        } zend_end_try();
                    }
                    /* Not an error here: the fatal is classified by the caller
                     * through PG(last_error_type). */
                    result = VPHP_OK;
                }
            }

            zend_destroy_static_vars(op_array);
            destroy_op_array(op_array);
            efree_size(op_array, sizeof(zend_op_array));
        }
    } zend_catch {
        /* A bailout; the caller classifies it through CG(unclean_shutdown). */
        result = VPHP_BAILOUT;
    } zend_end_try();

    zend_destroy_file_handle(&primary);

    if (old_cwd[0] != '\0') {
        php_ignore_value(VCWD_CHDIR(old_cwd));
    }

    return result;
}

VPHP_API int vphp_request_execute(const char *filename) {
    if (!g_engine_running) {
        return VPHP_NO_ENGINE;
    }
    if (!g_request_active) {
        return VPHP_NO_REQUEST;
    }

    PG(last_error_type) = 0;
    bailout_reset();

    int result = VPHP_OK;
    int state = BAILOUT_NONE;
    int saved = bailout_span_begin(state);
    int jumped = 0;

    JMP_BUF *outer = EG(bailout);
    JMP_BUF frame;
    EG(bailout) = &frame;

    if (SETJMP(frame) == 0) {
        result = run_script(filename);
    } else {
        /* A bailout raised outside the script's own guard. */
        jumped = 1;
    }

    EG(bailout) = outer;
    state = bailout_span_end(state, saved);

    if (jumped) {
        result = (state == BAILOUT_EXIT) ? VPHP_EXIT : VPHP_BAILOUT;
    } else if (state == BAILOUT_EXIT) {
        /* The script's own guard caught an exit that bailed out with no calling frame -- a
         * set_exception_handler() that rendered a page and exited, say. run_script() cannot tell
         * that from a real bailout (both arrive as a jump), so it reports BAILOUT; the span
         * classification is what knows better, because it consulted the exit observer. Trust it
         * over run_script, and only when the classification says exit. */
        result = VPHP_EXIT;
    }

#ifdef VPHP_HAS_DELAYED_OOM
    /* See the VPHP_HAS_DELAYED_OOM comment: while this state is HANDLED,
     * zend_call_function() refuses every callback, so the shutdown functions
     * and output handlers below would be skipped silently. Only HANDLED -- its
     * message was already released, and a still-PENDING error must be reported
     * by the first callback rather than dropped here. */
    if (EG(delayed_oom).state == ZEND_OOM_STATE_HANDLED) {
        EG(delayed_oom).state = ZEND_OOM_STATE_NONE;
    }
#endif

    /* Shutdown functions and output buffers must run BEFORE the response is
     * captured. `ob_start(); echo "hi";` otherwise returns an empty body,
     * because the content is still sitting in a userland buffer at script end
     * and ub_write never saw it. Both phases execute userland code, so both
     * need their own bailout guard. */
    saved = bailout_span_begin(state);
    zend_try {
        php_call_shutdown_functions();
    } zend_catch { } zend_end_try();
    php_free_shutdown_functions();
    state = bailout_span_end(state, saved);

    saved = bailout_span_begin(state);
    zend_try {
        php_output_end_all();
    } zend_catch { } zend_end_try();
    state = bailout_span_end(state, saved);

    if (state == BAILOUT_EXIT && result == VPHP_OK) {
        result = VPHP_EXIT;
    }

    /* Capture while the request is still live: SG(sapi_headers) and the
     * output buffer are request state. */
    capture_response_headers();
    g_status = SG(sapi_headers).http_response_code;

    const int fatal_mask = E_ERROR | E_CORE_ERROR | E_COMPILE_ERROR
                           | E_USER_ERROR | E_RECOVERABLE_ERROR | E_PARSE;
    if (PG(last_error_type) & fatal_mask) {
        g_fatal_seen = 1;
    }

    if (state == BAILOUT_GENUINE) {
        /* A genuine bailout is never something a script asks for, so whatever
         * status it set describes a response it never finished producing. */
        g_status = 500;
        if (PG(last_error_message)
            && strncmp(ZSTR_VAL(PG(last_error_message)),
                       "Maximum execution time of", 25) == 0) {
            /* A timeout's captured body is a legitimate error page: the fatal
             * message plus everything printed before it. It is delivered.
             * Every other bailout's body is truncated and is not. */
            result = VPHP_TIMEOUT;
        } else {
            result = VPHP_BAILOUT;
        }
    } else if (g_fatal_seen && g_status == 200) {
        /* An uncaught Throwable is reported through zend_error(..., E_ERROR |
         * E_DONT_BAIL), which prints the fatal and returns normally, so the
         * SETJMP above never fires. Without this check "Fatal error: Uncaught
         * Error" came back as 200 OK. The status is only overridden when it is
         * still the default, because a framework's own handler legitimately
         * sets its status before the engine records the fatal. */
        g_status = 500;
    }

    return result;
}

VPHP_API int vphp_request_finish(void) {
    if (!g_request_active) {
        return 0;
    }
    /* php_request_shutdown() guards each of its phases with its own zend_try,
     * but a bailout that escaped them with no outer jump buffer would reach
     * zend_bailout()'s "no bailout address" path and kill the process. */
    zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
    g_request_active = 0;

    /* Output a destructor emitted is deliberately not captured: the response
     * has already been read out, exactly as php-fpm discards output after
     * fastcgi_finish_request(). */

    /* The request strings are no longer referenced by the engine. */
    g_body = NULL;
    g_body_len = 0;
    g_body_pos = 0;
    g_cookie = NULL;
    g_server_keys = NULL;
    g_server_vals = NULL;
    g_server_count = 0;

    return 1;
}

VPHP_API int vphp_execute(const char *filename, const vphp_request_info *info) {
    int rc = vphp_request_begin(info);
    if (rc != VPHP_OK) {
        return rc;
    }
    return vphp_request_execute(filename);
}

VPHP_API int vphp_ini_set(const char *name, const char *value, int stage) {
    if (!g_engine_running) {
        return VPHP_NO_ENGINE;
    }
    zend_string *key = zend_string_init(name, strlen(name), 0);
    zend_result rc = zend_alter_ini_entry_chars(key, value, strlen(value),
                                                ZEND_INI_USER,
                                                (int)stage);
    zend_string_release(key);
    return rc == SUCCESS ? 0 : -1;
}

/* --------------------------------------------------------------- response */

VPHP_API int vphp_response_valid(void) {
    return g_attached;
}

VPHP_API const char *vphp_response_body(size_t *out_len) {
    if (out_len) {
        *out_len = g_output_len;
    }
    return g_output;
}

VPHP_API int vphp_response_status(void) {
    return g_status;
}

VPHP_API size_t vphp_response_header_count(void) {
    return g_span_count;
}

VPHP_API int vphp_response_header(size_t index, const char **name,
                                  size_t *name_len, const char **value,
                                  size_t *value_len) {
    if (index >= g_span_count) {
        return 0;
    }
    const vphp_header_span *s = &g_spans[index];
    if (name)     { *name = g_headers + s->name_off; }
    if (name_len) { *name_len = s->name_len; }
    if (value)    { *value = g_headers + s->value_off; }
    if (value_len){ *value_len = s->value_len; }
    return 1;
}

VPHP_API const char *vphp_request_log(size_t *out_len) {
    if (out_len) {
        *out_len = g_log_len;
    }
    return g_log;
}

VPHP_API int vphp_request_had_fatal(void) {
    return g_fatal_seen;
}
