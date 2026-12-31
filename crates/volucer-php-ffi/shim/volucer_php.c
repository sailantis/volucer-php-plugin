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
#include <stdarg.h>
#include <setjmp.h>
#include <limits.h>

#ifdef _MSC_VER
/* MSVC has no POSIX strtok_r; strtok_s has the same 3-argument semantics. */
static char *vphp_strtok_r(char *str, const char *delim, char **saveptr) {
    return strtok_s(str, delim, saveptr);
}
#define strtok_r vphp_strtok_r
#endif

#if !defined(_WIN32)
/* `dladdr` locates the engine's own directory so `opcache.so` beside it can be loaded, and
 * `access` tests the candidate. Both are POSIX; Windows uses `GetModuleHandle`/`GetFileAttributes`,
 * declared through <windows.h> below. */
#  include <dlfcn.h>
#  include <unistd.h>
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
#include "Zend/zend_smart_str.h"
#include "ext/standard/dl.h"
#include "ext/spl/spl_exceptions.h"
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

/* **Which mechanism enforces a request's deadline.**
 *
 * `ZEND_MAX_EXECUTION_TIMERS` is PHP's per-thread POSIX timer: `timer_create` with
 * `SIGEV_THREAD_ID` and `SIGRTMIN`, delivered to the owning thread and to no other
 * (`Zend/zend_max_execution_timer.c`). `configure` enables it by default for a ZTS build on
 * Linux and FreeBSD only; everywhere else `zend_set_timeout()` falls back to
 * `setitimer(ITIMER_PROF)`, which is one timer for the whole process.
 *
 * Under ZTS that difference decides the mechanism:
 *
 *   - per-thread timer (Linux/FreeBSD) -- PHP's own timer is exactly right, so the shim arms
 *     it on the lane thread and no monitor exists (`VPHP_PHP_PER_THREAD_TIMER`);
 *   - `setitimer` (macOS, Windows) -- a process-wide timer cannot describe concurrent
 *     requests, so the shim keeps its own monitor thread and a slot per lane instead
 *     (`VPHP_DEADLINE_MONITOR`).
 *
 * An NTS build defines neither: there is one interpreter on one thread, so a process-wide
 * timer is not a limitation and `vphp_arm_deadline` arms PHP's own directly. */
#if defined(ZTS) && defined(ZEND_MAX_EXECUTION_TIMERS)
#  define VPHP_PHP_PER_THREAD_TIMER 1
#endif
#if defined(ZTS) && !defined(VPHP_PHP_PER_THREAD_TIMER)
#  define VPHP_DEADLINE_MONITOR 1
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

/* Non-NULL for a request whose body is pulled in chunks by vphp_read_post()
 * instead of served from g_body. g_body_error holds the last negative
 * read_body code (-2 too large, -3 timed out, -1 read error). */
ZEND_TLS const vphp_body_source *g_body_source;
ZEND_TLS int g_body_error;

static int vphp_body_error_http_status(int code) {
    switch (code) {
        case -2: return 413;
        case -3: return 408;
        default: return 502;
    }
}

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

/* **Which thread owns the engine, as a comparable number.**
 *
 * Only an NTS build needs this, and it needs it for one decision: whether the thread asking to
 * attach is the one that started the engine. `g_engine_thread` cannot answer it — under NTS
 * `ZEND_TLS` is plain `static`, so that flag says "the engine thread exists" rather than "you are
 * the engine thread". Comparing it from another thread therefore reported success and let two
 * threads share one interpreter, which is precisely the corruption the refusal exists to prevent.
 * Measured: the guard passed for a second thread and the suite died of an access violation.
 *
 * The value is opaque and only ever compared for equality with itself. */
#ifdef ZTS
/* Not needed: TSRM gives each thread its own globals, so there is nothing to compare. */
#elif defined(_WIN32)
static unsigned long g_engine_owner_thread;
static unsigned long vphp_thread_identity(void) { return GetCurrentThreadId(); }
#else
/* `<pthread.h>` rather than assuming it: PHP's own headers pull it in on Linux, so an implicit
 * declaration here was invisible — measured as `conflicting types for 'pthread_self'` the first time
 * this file was compiled on Linux, because the implicit `int()` the C89 rule invents disagrees with
 * the real `pthread_t(void)`. Windows never saw it, since that arm uses `GetCurrentThreadId`. */
#include <pthread.h>
static unsigned long g_engine_owner_thread;
static unsigned long vphp_thread_identity(void) { return (unsigned long)pthread_self(); }
#endif

static int g_engine_running;
/* 1 on the thread that called vphp_engine_start(). That thread stays registered
 * with TSRM for the life of the engine, because php_module_shutdown() runs every
 * module's MSHUTDOWN, and those read thread-local globals (ASSERTG, for one).
 * Freeing the engine thread's globals before module shutdown segfaults in the
 * first module that touches its own globals. Cleared by vphp_engine_stop(), which
 * is what lets a second start register afresh -- tsrm_shutdown() has deleted the
 * TLS key by then, so nothing from the previous engine is still valid. */
ZEND_TLS int g_engine_thread;
static vphp_log_sink g_log_sink;

/* Set in a child that inherited a booted engine through `fork()`.
 *
 * Under NTS this is the whole point of the arrangement: the child runs on the thread it was forked
 * on, which `vphp_thread_identity()` reports as *different* from the parent's thread, so the
 * attach guard would refuse the very thread that has to serve the child's connections.
 * `vphp_adopt_after_fork()` re-records the owner so the guard stays meaningful (one thread) instead
 * of becoming a refusal of the only thread there is.
 *
 * Under ZTS it exists for a different reason, and the reason is a real hazard rather than a
 * convenience: TSRM's thread table is a linked list with a mutex, and a child inherited that table
 * with every other thread's globals pointing at memory only the *parent* process still owns. So an
 * inherited child refuses `vphp_thread_attach()`, and adoption is the only way in. It registers the
 * child's one thread afresh and then serves on it, which keeps "one thread holds the engine" true
 * for a child exactly as it is true for a parent.
 *
 * Cleared by `vphp_engine_stop()`, so a child that stops its engine cannot be mistaken for an
 * inherited one by anything that runs afterwards. */
static int g_engine_inherited;
/* The pid that adopted the engine, compared on every inherited attach.
 *
 * A `fork()` that happens *inside* a child hands the grandchild this flag too, and the grandchild
 * has to adopt again -- TSRM's fresh registration was the child's, not the grandchild's. Storing
 * the adopter's pid rather than a boolean is what distinguishes the two. */
static long g_engine_adopter_pid;
/* The pid that started the engine, so `vphp_adopt_after_fork()` can tell a child from the parent.
 *
 * A pid is reused after a process exits, and that is deliberately not guarded against: the compare
 * only decides whether adoption is refused, so a stale value can refuse a legitimate child (loud)
 * but cannot accept a parent (silent). The other order is the one that would corrupt. */
static long g_engine_parent_pid;
static char g_last_error[512];

/* Lines PHP produced OUTSIDE any request: module startup, a shared extension
 * that would not load, and module shutdown. Kept separate from the per-request
 * log because it outlives every request and belongs to the engine, not to an
 * answer.
 *
 * **It exists because this output had nowhere to go.** With PHP's compiled-in
 * defaults a startup failure is *displayed* rather than logged
 * (`display_startup_errors=1`, `log_errors=0`), and "display" for a SAPI means
 * `sapi_module.ub_write` -- our response buffer. Measured on a real 8.4
 * extension loaded into an 8.5 engine: the module-API mismatch was captured
 * into the *next request's body* as HTML. A 200 with an HTML warning in front of
 * the page. Two things fix it: the defaults below seed `log_errors=1` so PHP
 * takes the log path, and this buffer is where the sink's lines are collected
 * so a host can read them without installing its own sink. */
static char *g_lifecycle;
static size_t g_lifecycle_len;
static size_t g_lifecycle_cap;

/* The declared extensions the engine did not register, snapshotted at the end of
 * a successful start. See snapshot_missing_extensions(). */
static char g_missing[1024];
static size_t g_missing_len;

/* What this engine did: one line per lifecycle event, appended and never
 * cleared.
 *
 * # Why this is separate from the lifecycle log
 *
 * `g_lifecycle` holds what PHP *reported* -- warnings, an extension that would
 * not load. This holds what the *engine did*: it started, with this version, this
 * module API, this many modules, and it stopped cleanly (or did not).
 *
 * The distinction matters after a shutdown. PHP's own messages describe the
 * engine's inside; this is the only record of the boundary, and a supervisor
 * asking "did the last stop complete" has nowhere else to look, because
 * `g_lifecycle` says nothing when everything went right -- which is exactly the
 * case where "no news" and "the stop never ran" look identical. */
static char *g_report;
static size_t g_report_len;
static size_t g_report_cap;

/* php.ini lines for the next engine start. PHP holds the pointer for the life
 * of the process, so this has to outlive the call.
 *
 * `g_ini` is what the HOST supplied. `g_ini_effective` is what PHP is actually
 * given: our defaults first, then the host's lines. See build_effective_ini(). */
#define VPHP_INI_MAX 16384
static char g_ini[VPHP_INI_MAX];
static size_t g_ini_len;
static char g_ini_effective[VPHP_INI_MAX];

/* A stable non-NULL sentinel for SG(server_context).
 *
 * sapi_activate() only reads and parses the request body into $_POST when
 * SG(server_context) is non-NULL -- that is the gate cli_server and cgi use to
 * tell a real request from a CLI invocation. Our callbacks key off the
 * thread-local body pointer instead, so any stable address will do. */
static int g_server_context_marker;

/* Serialises writes to the `max_execution_time` entry on the monitor build.
 *
 * Under ZTS `EG(ini_directives)` is a *per-thread* copy (`zend_copy_ini_directives()` runs for
 * each thread from TSRM's new-thread handler), so two lanes altering the same directive touch
 * separate hash tables and the lock is not what makes the write safe. It is kept for the one
 * path that runs on the monitor build, where the directive is written as 0 and immediately
 * followed by a disarm; the lock serialises that pair against nothing else in this file and
 * costs a few hundred nanoseconds for the rare request that carries a deadline. The
 * per-thread-timer path writes the directive with no lock at all. */
#if defined(_WIN32)
#  include <windows.h>
static SRWLOCK g_ini_lock = SRWLOCK_INIT;
static void vphp_lock_ini(void)   { AcquireSRWLockExclusive(&g_ini_lock); }
static void vphp_unlock_ini(void) { ReleaseSRWLockExclusive(&g_ini_lock); }
static SRWLOCK g_engine_lock = SRWLOCK_INIT;
static void vphp_lock_engine(void)   { AcquireSRWLockExclusive(&g_engine_lock); }
static void vphp_unlock_engine(void) { ReleaseSRWLockExclusive(&g_engine_lock); }
static SRWLOCK g_monitor_lock = SRWLOCK_INIT;
static void vphp_lock_monitor(void)   { AcquireSRWLockExclusive(&g_monitor_lock); }
static void vphp_unlock_monitor(void) { ReleaseSRWLockExclusive(&g_monitor_lock); }
#else
#  include <pthread.h>
static pthread_mutex_t g_ini_lock = PTHREAD_MUTEX_INITIALIZER;
static void vphp_lock_ini(void)   { pthread_mutex_lock(&g_ini_lock); }
static void vphp_unlock_ini(void) { pthread_mutex_unlock(&g_ini_lock); }
static pthread_mutex_t g_engine_lock = PTHREAD_MUTEX_INITIALIZER;
static void vphp_lock_engine(void)   { pthread_mutex_lock(&g_engine_lock); }
static void vphp_unlock_engine(void) { pthread_mutex_unlock(&g_engine_lock); }
/* Serialises starting and stopping the deadline monitor. Never taken by the monitor itself, so a
 * stop may hold it across the join without deadlocking. Order where both are held: monitor first,
 * then engine. */
static pthread_mutex_t g_monitor_lock = PTHREAD_MUTEX_INITIALIZER;
static void vphp_lock_monitor(void)   { pthread_mutex_lock(&g_monitor_lock); }
static void vphp_unlock_monitor(void) { pthread_mutex_unlock(&g_monitor_lock); }
#endif

/* ---------------------------------------------------------- request timeouts
 *
 * # Why a deadline is not simply `zend_set_timeout()`
 *
 * On Linux, PHP 8.5 arms a *per-thread* POSIX timer (`ZEND_MAX_EXECUTION_TIMERS`,
 * `timer_create` with `SIGEV_THREAD_ID`), so a deadline armed on one worker says
 * nothing about another. On macOS that implementation does not exist — its
 * `zend_max_execution_timer.c` uses `SYS_gettid` and `CLOCK_BOOTTIME`, and
 * `configure` leaves the macro undefined, so the SDK's `main/php_config.h` says
 * `#undef ZEND_MAX_EXECUTION_TIMERS`. PHP therefore falls back to `setitimer`, and
 * **`setitimer` is process-wide**: there is one `ITIMER_*` per process, not one per
 * thread.
 *
 * Two defects follow, both measured on an Intel Mac with the 8.5.13 engine by
 * running `tests/engine.rs`:
 *
 *   1. **A deadline is silently cancelled by any other request.** `main.c`'s
 *      `OnUpdateTimeout` — the `max_execution_time` INI handler — calls
 *      `zend_unset_timeout()` and re-arms with the value *it* was given, and
 *      `php_request_shutdown()` disarms again. So a request with no deadline
 *      finishing beside one with a deadline removes it. The symptom is a hang:
 *      `while (true) { }` under a one-second deadline ran for seventeen minutes at
 *      99.8% CPU. The loop was spinning, which is how it is known that no signal
 *      ever arrived — a *deadlocked* test would have burned no CPU.
 *
 *   2. **A signal can be delivered to the wrong thread.** PHP's handler bails out
 *      of whatever is running on the thread it lands on. On Linux the timer names
 *      its thread; on macOS the kernel picks one. Measured: two concurrent requests
 *      produce a 500 carrying *the other test's* "Maximum execution time of 1
 *      second exceeded", or succeed while their own request is untouched.
 *
 * # What is done instead
 *
 * On **Linux and FreeBSD** PHP has a per-thread timer, so none of that applies and the shim
 * uses it: `vphp_arm_deadline` arms PHP's timer on the lane thread, `vphp_arm_php_timer`
 * mirrors the request's budget into the (per-thread) `max_execution_time` entry, and no
 * monitor exists.
 *
 * On **macOS and Windows**, where PHP's timer is process-wide, PHP's own timer is never
 * armed -- the disarm is in `vphp_disarm_php_timer()`, the `VPHP_INI_DEFAULTS` seed and the
 * per-request INI write -- so no thread can cancel another thread's deadline. Instead each
 * engine thread records a deadline, and one monitor thread raises PHP's own interrupt on
 * the owning thread when it passes.
 *
 * Raising it by storing into another thread's executor globals is not invented
 * here: it is what PHP's own Windows implementation does. `tq_timer_cb` in
 * `zend_execute_API.c` receives a `zend_executor_globals *` and stores
 * `vm_interrupt` and `timed_out` through it. The VM then raises `zend_timeout()`
 * in the timed thread, between opcodes and on that thread's own stack, so
 * `PG(last_error_message)` is byte-for-byte what a native timeout produces and
 * the bailout lands inside this file's guards.
 *
 * The monitor costs one thread per process and a mutex taken only when a deadline is
 * armed or disarmed — never on the path of a request without a deadline.
 */
#ifdef VPHP_DEADLINE_MONITOR  /* ZTS on a platform without PHP's per-thread POSIX timer */

#define VPHP_MAX_ENGINE_THREADS 256

/* **The monitor exists only where PHP's own timer cannot express a per-request deadline.**
 * Under ZTS each request runs on its own thread, so a per-request deadline has to be
 * delivered to *that* thread: `zend_set_timeout()` is per-thread when PHP was built with
 * `ZEND_MAX_EXECUTION_TIMERS` (Linux/FreeBSD, `VPHP_PHP_PER_THREAD_TIMER`) and process-wide
 * (`setitimer`) everywhere else, and a process-wide timer cannot describe concurrent
 * requests. So where the platform gives PHP no per-thread timer, the shim keeps a monitor
 * thread and a slot per lane instead (see the request-timeouts note above).
 *
 * Where PHP does have per-thread timers, and under NTS (one interpreter on one thread, so
 * PHP's timer is exactly right), the monitor is compiled out entirely: no extra thread per
 * process, and no slot table whose `eg` pointers would have to survive a `fork()`. */
typedef struct {
    /* The thread's executor globals, captured at attach. NULL for a free slot. */
    zend_executor_globals *eg;
    /* Absolute monotonic deadline in milliseconds; 0 when not armed. */
    zend_long deadline_ms;
} vphp_deadline_slot;

/* Guarded by g_engine_lock. A fixed table bounded by VPHP_MAX_ENGINE_THREADS is
 * enough because an engine thread is a lane, and a pool larger than that is not a
 * deployment this shim serves. Overflow is refused at attach rather than silently
 * dropping the deadline. */
static vphp_deadline_slot g_deadline_slots[VPHP_MAX_ENGINE_THREADS];
ZEND_TLS int g_deadline_slot = -1;   /* this thread's slot, or -1 */
static int g_monitor_running;
/* Set by vphp_stop_monitor(): the monitor leaves its loop, and the join in vphp_stop_monitor()
 * waits for it to actually be gone. */
static int g_monitor_stop;
static int g_monitor_live;              /* a thread exists and has not been joined */
#if defined(_WIN32)
static HANDLE g_monitor_thread;
#else
static pthread_t g_monitor_thread;
#endif

#if defined(_WIN32)
static CONDITION_VARIABLE g_deadline_cv = CONDITION_VARIABLE_INIT;

/* Windows has no `clock_gettime`, and MSVC does not define `CLOCK_MONOTONIC` at all. `GetTickCount64`
 * is monotonic milliseconds since boot, which is exactly what a deadline needs. Found by compiling on
 * Windows: this file had reached for `clock_gettime` unconditionally. */
static zend_long vphp_now_ms(void) {
    return (zend_long)GetTickCount64();
}

/* Sleep until `wake_at` or until any deadline is published. Defined under ZTS below, where the
 * monitor exists; an NTS build has no monitor to wake. */
#else   /* !_WIN32 */
#include <errno.h>
static pthread_cond_t g_deadline_cv = PTHREAD_COND_INITIALIZER;

/* Monotonic milliseconds. `CLOCK_MONOTONIC` is in the id space `clock_gettime`
 * accepts on Darwin as well as on Linux. */
static zend_long vphp_now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (zend_long)ts.tv_sec * 1000 + (zend_long)(ts.tv_nsec / 1000000);
}
#endif  /* _WIN32 */

/* Sleep until `wake_at` or until any deadline is published. A spurious wakeup costs
 * one extra pass over the table, which is why the loop condition is the clock rather
 * than a generation counter. */
static void vphp_deadline_wait(zend_long wake_at) {
#if defined(_WIN32)
    vphp_lock_engine();
    for (;;) {
        zend_long now = vphp_now_ms();
        if (!g_monitor_running || g_monitor_stop || now >= wake_at) {
            break;
        }
        DWORD millis = wake_at > now ? (DWORD)(wake_at - now) : 0;
        SleepConditionVariableSRW(&g_deadline_cv, &g_engine_lock, millis, 0);
    }
    vphp_unlock_engine();
#else
    for (;;) {
        vphp_lock_engine();
        zend_long now = vphp_now_ms();
        if (!g_monitor_running || g_monitor_stop || now >= wake_at) {
            vphp_unlock_engine();
            return;
        }
        /* Wake early if a nearer deadline appeared while we slept. */
        zend_long wait = wake_at - now;
        zend_long nearest = 0;
        for (int i = 0; i < VPHP_MAX_ENGINE_THREADS; i++) {
            zend_long d = g_deadline_slots[i].deadline_ms;
            if (d != 0 && (nearest == 0 || d < nearest)) {
                nearest = d;
            }
        }
        if (nearest != 0 && nearest < wake_at) {
            wait = nearest > now ? nearest - now : 0;
        }
        struct timespec ts;
        ts.tv_sec = (time_t)(wait / 1000);
        ts.tv_nsec = (long)(wait % 1000) * 1000000L;
        pthread_cond_timedwait(&g_deadline_cv, &g_engine_lock, &ts);
        vphp_unlock_engine();
    }
#endif
}

/* Wake the monitor because the table changed. */
static void vphp_deadline_poke(void) {
    vphp_lock_engine();
#if defined(_WIN32)
    WakeAllConditionVariable(&g_deadline_cv);
#else
    pthread_cond_broadcast(&g_deadline_cv);
#endif
    vphp_unlock_engine();
}

/* The monitor: the nearest deadline, then interrupt every thread whose deadline has
 * passed. Repeats until nothing is armed. */
static void vphp_deadline_scan(void) {
    vphp_lock_engine();
    zend_long now = vphp_now_ms();
    zend_long nearest = 0;
    int fired = 0;
    for (int i = 0; i < VPHP_MAX_ENGINE_THREADS; i++) {
        zend_long d = g_deadline_slots[i].deadline_ms;
        if (d == 0) {
            continue;
        }
        if (now >= d) {
            /* Store into *that* thread's globals, exactly as tq_timer_cb does on
             * Windows. Its own VM turns this into zend_timeout() on its next
             * opcode boundary. */
            zend_executor_globals *eg = g_deadline_slots[i].eg;
            if (eg != NULL) {
                zend_atomic_bool_store_ex(&eg->vm_interrupt, true);
                zend_atomic_bool_store_ex(&eg->timed_out, true);
                g_deadline_slots[i].deadline_ms = 0;
                fired++;
            }
        } else if (nearest == 0 || d < nearest) {
            nearest = d;
        }
    }
    vphp_unlock_engine();

    if (!fired) {
        /* Nothing was due: sleep until the nearest. A publish during the sleep wakes
         * this because vphp_deadline_poke broadcasts. */
        vphp_deadline_wait(nearest != 0 ? nearest : vphp_now_ms() + 1000);
    }
}

#if defined(_WIN32)
static DWORD WINAPI vphp_deadline_monitor(LPVOID arg) {
    (void)arg;
    for (;;) {
        vphp_lock_engine();
        int stop = g_monitor_stop;
        vphp_unlock_engine();
        if (stop) {
            break;
        }
        vphp_deadline_scan();
    }
    return 0;
}
#else
static void *vphp_deadline_monitor(void *arg) {
    (void)arg;
    for (;;) {
        vphp_lock_engine();
        int stop = g_monitor_stop;
        vphp_unlock_engine();
        if (stop) {
            break;
        }
        vphp_deadline_scan();
    }
    return NULL;
}
#endif

/* Start the monitor. Called with both the monitor and the engine lock held, so no concurrent
 * stop can observe a half-started thread.
 *
 * **The thread is joinable and is stopped when the last lane unregisters.** It used to be
 * detached and left running for the life of the process, and that is a crash as soon as a host
 * unloads the module: a test (or a host that opens the plugin, detaches, and drops the library)
 * `dlclose`s `libvolucer_php.so` while the monitor is asleep in `pthread_cond_timedwait` inside
 * its text. The next wakeup then executes unmapped code — measured as a SIGSEGV in the monitor
 * thread after every response had already been printed, which is why the `extension_crash`
 * suite failed on Linux while Windows passed (the Windows job's DLL is not unloaded). */
static void vphp_start_monitor(void) {
    g_monitor_stop = 0;
#if defined(_WIN32)
    HANDLE thread = CreateThread(NULL, 0, vphp_deadline_monitor, NULL, 0, NULL);
    if (thread != NULL) {
        g_monitor_thread = thread;
        g_monitor_running = 1;
        g_monitor_live = 1;
    }
#else
    pthread_t thread;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    if (pthread_create(&thread, &attr, vphp_deadline_monitor, NULL) == 0) {
        g_monitor_thread = thread;
        g_monitor_running = 1;
        g_monitor_live = 1;
    }
    pthread_attr_destroy(&attr);
#endif
}

/* Stop and join the monitor. Called with the monitor lock held and the engine lock NOT held:
 * the join waits for a thread that takes the engine lock, so holding it here would deadlock. */
static void vphp_stop_monitor_locked(void) {
    if (!g_monitor_live) {
        return;
    }
    vphp_lock_engine();
    g_monitor_stop = 1;
    g_monitor_running = 0;
#if defined(_WIN32)
    WakeAllConditionVariable(&g_deadline_cv);
#else
    pthread_cond_broadcast(&g_deadline_cv);
#endif
    vphp_unlock_engine();
#if defined(_WIN32)
    WaitForSingleObject(g_monitor_thread, INFINITE);
    CloseHandle(g_monitor_thread);
    g_monitor_thread = NULL;
#else
    pthread_join(g_monitor_thread, NULL);
    g_monitor_thread = (pthread_t)0;
#endif
    g_monitor_live = 0;
}

#else  /* !VPHP_DEADLINE_MONITOR */

/* **The monitor's bookkeeping, when the monitor is compiled out.** Either PHP was built with
 * per-thread POSIX timers (`VPHP_PHP_PER_THREAD_TIMER`), in which case `vphp_arm_deadline`
 * arms PHP's own timer on the lane thread, or this is an NTS engine, where one interpreter on
 * one thread makes PHP's process-wide timer exact. The call sites name the same symbols under
 * both models, so no other function in this file has to know which mechanism is compiled in.
 *
 * Under ZTS `vphp_deadline_register` succeeds: every lane's deadline lives in PHP's own
 * per-thread timer, so there are no slots to hand out. Under NTS it still refuses, which is
 * what turns `Engine::attach()` on a second thread into an error rather than the silent
 * corruption described at the top of this file. `g_deadline_slot` stays declared so the
 * checks in `vphp_thread_attach` compile unchanged. */
ZEND_TLS int g_deadline_slot = -1;

#define vphp_deadline_poke()   ((void)0)

static int vphp_deadline_register(void) {
#ifdef ZTS
    return 0;
#else
    return -1;
#endif
}

static void vphp_deadline_unregister(void) {}

static void vphp_deadline_release_all(void) {}

#endif  /* VPHP_DEADLINE_MONITOR */

#ifdef VPHP_DEADLINE_MONITOR
/* Take this thread's slot. Called from vphp_thread_attach(), after ts_resource() so
 * that the globals pointer is this thread's own copy. Returns 0 on success.
 *
 * **The slot's lifetime is one engine, not one thread.** `tsrm_shutdown()` frees every
 * thread's globals, so after `Engine::stop()` the pointer this stores — and
 * `tsrm_get_ls_cache()` itself — refer to freed memory. It also deletes the TLS key and
 * resets `tsrm_startup`'s latch, so the next startup is a real one and every thread must
 * register again. `vphp_engine_stop()` therefore drops every slot, and
 * `vphp_thread_attach()` must register before this reads `&EG()`.
 * This was a real bug: a restart left the old thread's slot armed, and the monitor wrote
 * into a freed `zend_executor_globals`. It showed up as an intermittent macOS crash in a
 * sibling test, which is what a stale pointer looks like from the outside.
 *
 * **Under NTS this always fails, deliberately.** There is exactly one executor, so there is
 * nowhere for a second lane's deadline to be recorded — and, more importantly, there is
 * nowhere for its *request state* to go either. Returning -1 here is what turns
 * `Engine::attach()` on a second thread into an error instead of the silent corruption
 * described at the top of this file. */
static int vphp_deadline_register(void) {
#ifndef ZTS
    return -1;
#else
    /* `ZEND_MODULE_GLOBALS_BULK(executor)` is how PHP's own Windows timer callback
     * obtains another thread's executor globals (main/zend_execute_API.c, tq_timer_cb).
     * `&EG()` cannot be used: EG is a function-like macro that needs a member name. */
    zend_executor_globals *eg = ZEND_MODULE_GLOBALS_BULK(executor);
    if (eg == NULL) {
        return -1;
    }
    /* Monitor lock first: it serialises "start the thread" against "the last unregister
     * stopped it", and it is the lock the joiner holds. Lock order everywhere is
     * monitor, then engine. */
    vphp_lock_monitor();
    vphp_lock_engine();
    /* **Idempotent per thread, matched by the globals pointer rather than by the TLS index.**
     * `vphp_thread_attach()` runs more than once for one thread — `Engine::start()` attaches the
     * engine thread and the host attaches the same thread again through the ABI — and each call
     * used to take a *second* slot for the same executor globals. The table then never emptied on
     * detach, so the monitor was never stopped and a host that unloaded the module crashed in the
     * still-running thread. Matching `eg` rather than trusting `g_deadline_slot` also covers a
     * stale TLS index after `vphp_engine_stop()` cleared the table under a lane thread. */
    if (g_deadline_slot >= 0 && g_deadline_slot < VPHP_MAX_ENGINE_THREADS
        && g_deadline_slots[g_deadline_slot].eg == eg) {
        vphp_unlock_engine();
        vphp_unlock_monitor();
        return 0;
    }
    if (!g_monitor_live) {
        vphp_start_monitor();
    }
    if (!g_monitor_running) {
        vphp_unlock_engine();
        vphp_unlock_monitor();
        return -1;
    }
    int slot = -1;
    for (int i = 0; i < VPHP_MAX_ENGINE_THREADS; i++) {
        if (g_deadline_slots[i].eg == NULL) {
            g_deadline_slots[i].eg = eg;
            g_deadline_slots[i].deadline_ms = 0;
            slot = i;
            break;
        }
    }
    vphp_unlock_engine();
    vphp_unlock_monitor();
    g_deadline_slot = slot;
    return slot < 0 ? -1 : 0;
#endif
}

/* Give the slot back. Called from vphp_thread_detach(), and from vphp_engine_stop() for
 * the engine thread; it must disarm first, because a stale pointer to freed globals
 * would be written by the monitor. Idempotent, which the stop path relies on.
 *
 * When this was the last slot, the monitor is stopped and joined. The module can then be
 * unloaded (`dlclose`/`FreeLibrary`) without a thread still executing in its text — see the
 * note on vphp_start_monitor. */
static void vphp_deadline_unregister(void) {
#ifdef ZTS
    if (g_deadline_slot < 0) {
        return;
    }
    vphp_lock_monitor();
    vphp_lock_engine();
    g_deadline_slots[g_deadline_slot].eg = NULL;
    g_deadline_slots[g_deadline_slot].deadline_ms = 0;
    int remaining = 0;
    for (int i = 0; i < VPHP_MAX_ENGINE_THREADS; i++) {
        if (g_deadline_slots[i].eg != NULL) {
            remaining++;
        }
    }
    vphp_unlock_engine();
    if (remaining == 0) {
        vphp_stop_monitor_locked();
    }
    vphp_unlock_monitor();
    g_deadline_slot = -1;
#endif
}

/* Drop every slot. Called from vphp_engine_stop(): after `php_module_shutdown()` has
 * released the TSRM table, no slot in the process points at anything that still exists,
 * including any lane whose `Thread` token is still alive in the host.
 *
 * The monitor is stopped here too, so a host that stops the engine can unload the module,
 * and a restart starts a fresh monitor thread on the next attach. */
static void vphp_deadline_release_all(void) {
#ifdef ZTS
    vphp_lock_monitor();
    vphp_lock_engine();
    for (int i = 0; i < VPHP_MAX_ENGINE_THREADS; i++) {
        g_deadline_slots[i].eg = NULL;
        g_deadline_slots[i].deadline_ms = 0;
    }
    vphp_unlock_engine();
    vphp_stop_monitor_locked();
    vphp_unlock_monitor();
    g_deadline_slot = -1;
#endif
}

#endif  /* VPHP_DEADLINE_MONITOR */

/* Neutralise PHP's own execution timer on this thread.
 *
 * **Only the monitor build needs this**, and only because its enforcement is not PHP's timer:
 * the monitor raises the deadline by writing into the owning thread's executor globals, so
 * PHP's own timer must be kept out of the way or a neighbour's `setitimer` (one per process on
 * macOS) would cancel or misdeliver a deadline. `zend_unset_timeout()` is safe to call when
 * nothing is armed -- it checks `EG(timeout_seconds)` and returns.
 *
 * Why the disarm exists at all: `php_request_startup()` and `php_execute_script()` arm the
 * timer from `INI_INT("max_execution_time")`. Seeding the directive with 0 makes those arms
 * zero-length, but a host's own `php.ini` may carry a non-zero value, and the INI handler
 * re-arms on any modification. So the shim disarms rather than merely not arming.
 *
 * On the per-thread-timer and NTS builds PHP's timer *is* the enforcement, and this is never
 * called. */
static void vphp_disarm_php_timer(void) {
    zend_try {
        zend_unset_timeout();
    } zend_end_try();
    EG(timeout_seconds) = 0;
}

/* Whether this thread has already had the timer's signal handler installed by an arm. The
 * disposition is process-wide and nothing in PHP or this shim removes it, but the signal mask
 * is per-thread, so the first `zend_set_timeout(..., 1)` on each thread is what unblocks it.
 * `php_request_startup()` already does that for every request on the lane threads; a lane that
 * only ever runs the worker loop arms its own. */
ZEND_TLS int vphp_timer_signals_installed;

/* Put `seconds` (0 = no limit) on PHP's own timer, on this thread. `reset_signals` is 1 only
 * where the handler is not yet known to be installed on this thread, which saves an
 * rt_sigaction + rt_sigprocmask pair on every arm after the first -- the pair ePHPm's own arm
 * skips for the same reason. */
static void vphp_arm_php_timer_now(zend_long seconds) {
    if (seconds <= 0) {
        vphp_disarm_php_timer();
        return;
    }
    bool reset_signals = (vphp_timer_signals_installed == 0);
    zend_try {
        zend_set_timeout(seconds, reset_signals);
    } zend_end_try();
    vphp_timer_signals_installed = 1;
}

/* Arm PHP's own per-thread execution timer (`VPHP_PHP_PER_THREAD_TIMER`), and mirror the
 * enforced limit into the `max_execution_time` INI entry so `ini_get('max_execution_time')`
 * reports the budget this request is actually running under rather than the 0 the embed SAPI
 * leaves behind.
 *
 * **The hot path is one `timer_settime`.** Writing the INI entry is skipped when it already
 * reads `secs` -- in worker mode it does on every iteration after the first, in per-request
 * mode `zend_ini_deactivate()` has restored it, so it is rewritten only when needed. When the
 * entry is written, `OnUpdateTimeout` (main/main.c) calls `zend_unset_timeout()` then
 * `zend_set_timeout(secs, 0)`, a complete arm; that is why `EG(timeout_seconds)` is checked
 * afterwards to see whether a second, direct arm is needed. `secs == 0` (no deadline) is
 * written as `"0"` for the same reason: worker mode's reset leaves the previous request's
 * value in the entry, and a host's own php.ini may carry a non-zero one, so without the write
 * `ini_get()` would report a budget that is not being enforced. This mirrors ePHPm's own
 * `ephpm_arm_exec_timer()`.
 *
 * **No lock is needed on the INI write.** Under ZTS `EG(ini_directives)` is a per-thread copy
 * (`zend_copy_ini_directives()` runs for each thread from TSRM's new-thread handler) and
 * `EG(modified_ini_directives)` is per-thread too, so two lanes altering the same directive
 * touch separate hash tables. */
static void vphp_arm_php_timer(zend_long seconds) {
    zend_long secs = seconds > 0 ? seconds : 0;
    char buf[32];
    int n = snprintf(buf, sizeof(buf), "%ld", (long)secs);
    bool armed = false;
    if (n > 0 && (size_t)n < sizeof(buf)) {
        zend_ini_entry *entry = zend_hash_str_find_ptr(
            EG(ini_directives), ZEND_STRL("max_execution_time"));
        bool ini_current = entry && entry->value
            && zend_string_equals_cstr(entry->value, buf, (size_t)n);
        if (!ini_current) {
            zend_try {
                zend_string *key = zend_string_init(ZEND_STRL("max_execution_time"), 0);
                zend_result rc = zend_alter_ini_entry_chars(
                    key, buf, (size_t)n, ZEND_INI_USER, ZEND_INI_STAGE_RUNTIME);
                zend_string_release(key);
                armed = rc == SUCCESS && EG(timeout_seconds) == secs;
            } zend_end_try();
        }
    }
    if (!armed) {
        vphp_arm_php_timer_now(secs);
    }
}

/* Arm, re-arm, or (seconds == 0) disarm this thread's deadline.
 *
 * Under ZTS with a monitor (macOS/Windows, `VPHP_DEADLINE_MONITOR`) this records a deadline
 * the monitor delivers, because PHP's own timer is process-wide (`setitimer`) and a
 * neighbouring request finishing could cancel this one's. See the note above the slot table.
 *
 * Under NTS, and under ZTS where PHP has per-thread POSIX timers (`VPHP_PHP_PER_THREAD_TIMER`),
 * PHP's own timer is exactly right -- one interpreter on one thread, or one POSIX timer per
 * lane thread -- and is armed directly. A deadline then fires with PHP's own message, its own
 * `zend_timeout()` and its own bailout, with no monitor thread to start and no slot to keep. */
static void vphp_arm_deadline(zend_long seconds) {
#ifdef VPHP_DEADLINE_MONITOR
    if (g_deadline_slot < 0) {
        return;
    }
    vphp_lock_engine();
    g_deadline_slots[g_deadline_slot].deadline_ms =
        seconds > 0 ? vphp_now_ms() + seconds * 1000 : 0;
    vphp_unlock_engine();
    if (seconds > 0) {
        vphp_deadline_poke();
    }
#else
    /* `VPHP_PHP_PER_THREAD_TIMER` (ZTS on Linux/FreeBSD) and NTS both use PHP's own timer:
     * on the first the timer is per-thread, on the second there is only one thread, and
     * `vphp_arm_php_timer` covers both -- it writes the INI entry only when needed and lets
     * its `OnUpdateTimeout` do the arm, falling back to a direct `zend_set_timeout`. */
    vphp_arm_php_timer(seconds);
#endif
}



static void set_last_error(const char *what) {
    snprintf(g_last_error, sizeof(g_last_error), "%s", what ? what : "unknown");
}

/* Our error-reporting defaults, in front of whatever the host supplied.
 *
 * PHP's compiled-in defaults are the CLI/web-server ones, and two of them are
 * wrong for this SAPI in a way that is invisible until something goes wrong:
 *
 *   - `log_errors=0`. Everything PHP reports therefore takes the *display*
 *     path, and `vphp_log_message` -- the only place `vphp_request_log` and the
 *     host's log sink are fed -- is never called. Measured: `trigger_error(...,
 *     E_USER_WARNING)` with no host ini produced `log=""` and the warning in
 *     the body. The documented contract in volucer_php.h ("PHP's own error-log
 *     lines produced during this request") was empty by default, so a host that
 *     did not know to set `log_errors` got no diagnostics at all.
 *   - `display_startup_errors=1`. A shared extension that fails at module
 *     startup is *displayed*, which for a SAPI means `ub_write`, which is our
 *     response buffer -- but no request is open at that moment. Measured: the
 *     module-API mismatch for a real 8.4 extension appeared as HTML in the body
 *     of the *first request after startup*. A 200 with a warning glued to the
 *     front of the page, on a request that had nothing to do with it.
 *
 * `display_errors` deliberately stays ON: an uncaught fatal arriving in the body
 * is what a SAPI is supposed to do, and `tests/abi.rs` asserts that the fatal's
 * message reaches the body. With `log_errors` also on, the same message goes to
 * both places, which is what php-fpm does and what an operator expects.
 *
 * The host's own lines come last, because `php_ini_parser_cb` lets the last
 * occurrence of a directive win within `sapi_module.ini_entries`. A host that
 * wants PHP's stock behaviour can therefore put `log_errors=0` in its ini and
 * get exactly that: these are defaults, not policy. */
static const char *const VPHP_INI_DEFAULTS =
    "log_errors=1\n"
    "display_startup_errors=0\n"
    "html_errors=0\n"
/* **`opcache.enable_cli=1` is what makes a boot shared by the forked children.**
*
* The embed SAPI is a `cli`-family SAPI as far as OPcache is concerned, and PHP ships
* `opcache.enable_cli=0`, so without this the engine's OPcache is disabled unless the host
* declares `zend_extension=opcache` *and* enables it. The consequence for `--serve` is that
* each forked child would compile every script itself, which is exactly the boot cost the
* mode exists to avoid.
*
* Harmless everywhere else: a host that does not load OPcache has nothing to enable, and one
* that loads it and writes its own line still overrides this, because the defaults come
* first. */
"opcache.enable_cli=1\n"
    /* **On the monitor build (ZTS on macOS/Windows) PHP's own execution timer must never be
     * armed, so this starts at 0.**
     *
     * `vphp_request_begin` writes `max_execution_time` per request to publish the request's
     * deadline, and PHP's INI handler for that directive (`OnUpdateTimeout` in `main/main.c`)
     * calls `zend_set_timeout()` as a side effect. On Linux that is a per-thread POSIX timer and
     * harmless; on macOS there is no per-thread timer, so it becomes `setitimer`, which is
     * process-wide. Seeding 0 here does not stop the write -- it makes the write's side effect
     * arm *zero seconds*, which `zend_set_timeout_ex` treats as "no timer". The deadline itself
     * is enforced by the monitor thread, per thread. See the request-timeouts note.
     *
     * On the per-thread-timer build (ZTS on Linux/FreeBSD) the directive is the enforced budget:
     * `vphp_request_begin` writes the request's seconds into it, PHP's own `OnUpdateTimeout` arms
     * the per-thread timer from it, and `ini_get('max_execution_time')` reports it. There the
     * seed value 0 is just the pre-request state.
     *
     * **A host's `max_execution_time` in its own php.ini never limits anything**, whichever build
     * this is: `vphp_request_begin` overwrites the directive from `Request::timeout` (or 0), and
     * on the monitor build the shim disarms whatever the host's value armed. A deadline is a
     * property of a *request*, not of the engine -- a shared directive cannot describe concurrent
     * requests, and on macOS the last writer would set everybody's deadline. So the request field
     * is the only way to set a budget. This default is first, so a host that writes its own line
     * still overrides it, with the observable effect above. */
    "max_execution_time=0\n";

/* Filled at the end of a successful start; see its definition. Declared here
 * because `engine_start_locked` is above it in the file. */
static void snapshot_missing_extensions(void);

/* ------------------------------------------------------------ OPcache before 8.5
 *
 * **PHP 8.3 and 8.4 build OPcache as a shared extension** (`ext/opcache/config.m4` sets
 * `ext_shared=yes` unconditionally: "Always build as shared extension"), so an embed engine built
 * with `--enable-opcache` does not contain it -- the engine has no accelerator until
 * `zend_extension=opcache` is loaded before `php_module_startup()`, and loading it is the only
 * thing that makes it exist. 8.5 makes it builtin and always loaded (`UPGRADING`: "the build does
 * not produce opcache.so or php_opcache.dll anymore"), and warns about a `zend_extension` line for
 * it -- so this is done only when the file is actually beside the engine.
 *
 * The engine's directory is found through `dladdr` on `php_module_startup`, which lives in
 * `libphp.so`/`php8ts.dll` rather than in the host binary or the module: the packaged layout puts
 * the engine, the module and the host in one directory, while a build tree keeps the engine in
 * the SDK's `lib/` and the executable in `target/release`, and only the engine's own location
 * finds `opcache.so` in both. On Windows `php_opcache.dll` is in the runtime zip's `ext/`
 * subdirectory, which the SDK keeps as `<sdk>/ext/`, so both are probed.
 *
 * **A statically linked engine has no `libphp` file to locate**, so the second directory is the
 * SDK's `lib/` as a build-time path (`VPHP_SDK_LIB_DIR`, emitted by build.rs). That is what makes
 * the static Linux host -- `--serve` on 8.3 -- load OPcache from its SDK during the test run;
 * a packaged static host does not exist, since a module cannot link a static engine.
 *
 * Returns the absolute path in `out`, or 0 when there is nothing to load (PHP >= 8.5, or no
 * shared OPcache beside the engine). */
static int find_opcache_extension(char *out, size_t out_len) {
#if PHP_VERSION_ID >= 80500
    (void)out;
    (void)out_len;
    return 0;
#else
    char dirs[2][4096];
    int dir_count = 0;
#if defined(_WIN32)
    {
        HMODULE engine = GetModuleHandleA("php8ts.dll");
        if (!engine) {
            engine = GetModuleHandleA("php8.dll");
        }
        if (!engine) {
            engine = GetModuleHandleA("php8embed.dll");
        }
        if (engine) {
            char dir[4096];
            DWORD n = GetModuleFileNameA(engine, dir, (DWORD)sizeof(dir));
            if (n == 0 || n >= sizeof(dir)) {
                dir[0] = '\0';
            }
            /* The engine's own directory, not the file. */
            char *slash = strrchr(dir, '\\');
            if (!slash) {
                slash = strrchr(dir, '/');
            }
            if (slash) {
                *slash = '\0';
            } else {
                dir[0] = '\0';
            }
            if (dir[0] != '\0') {
                strcpy(dirs[dir_count++], dir);
            }
        }
    }
#else
    {
        Dl_info info;
        /* `php_module_startup` is in the engine whether it is a shared object or linked
         * statically, and in the shared case `dladdr` reports libphp's path. */
        if (dladdr((void *)&php_module_startup, &info) != 0 && info.dli_fname) {
            const char *slash = strrchr(info.dli_fname, '/');
            size_t dir_len = slash ? (size_t)(slash - info.dli_fname) : 0;
            if (dir_len > 0 && dir_len < sizeof(dirs[0])) {
                memcpy(dirs[dir_count], info.dli_fname, dir_len);
                dirs[dir_count][dir_len] = '\0';
                dir_count++;
            }
        }
    }
#endif
#ifdef VPHP_SDK_LIB_DIR
    if (dir_count < 2) {
        snprintf(dirs[dir_count], sizeof(dirs[dir_count]), "%s", VPHP_SDK_LIB_DIR);
        dir_count++;
    }
#endif
    if (dir_count == 0) {
        return 0;
    }
    /* On Windows the runtime zip keeps shared extensions in `ext/` beside the engine; on Unix
     * `make install` puts `opcache.so` in an ABI-keyed directory, which `build-php-sdk.sh` then
     * copies into `lib/` beside the engine because that is where the engine's own directory is. */
#if defined(_WIN32)
    const char *candidates[] = {"ext/php_opcache.dll", "php_opcache.dll", NULL};
#else
    const char *candidates[] = {"opcache.so", NULL};
#endif
    char path[4096];
    for (int d = 0; d < dir_count; d++) {
        for (const char **c = candidates; *c; c++) {
            int n = snprintf(path, sizeof(path), "%s/%s", dirs[d], *c);
            if (n <= 0 || (size_t)n >= sizeof(path)) {
                continue;
            }
#if defined(_WIN32)
            if (GetFileAttributesA(path) != INVALID_FILE_ATTRIBUTES) {
#else
            if (access(path, R_OK) == 0) {
#endif
                if (strlen(path) + 1 > out_len) {
                    return 0;
                }
                strcpy(out, path);
                return 1;
            }
        }
    }
    return 0;
#endif
}

/* Whether the host's own lines already load OPcache through `zend_extension`, in which case the
 * shim must not add a second one: `zend_load_extension_handle` refuses a duplicate and prints
 * "Cannot load Zend OPcache - it was already loaded" to stderr. */
static int host_loads_opcache(void) {
    const char *cursor = g_ini;
    while (*cursor) {
        const char *line_end = strchr(cursor, '\n');
        size_t len = line_end ? (size_t)(line_end - cursor) : strlen(cursor);
        /* Skip leading whitespace so an indented ini entry still matches. */
        const char *s = cursor;
        while (len > 0 && (*s == ' ' || *s == '\t')) {
            s++;
            len--;
        }
        if (len >= 14 && strncasecmp(s, "zend_extension", 14) == 0) {
            const char *p = s + 14;
            const char *end = s + len;
            while (p < end) {
                if (end - p >= 7 && strncasecmp(p, "opcache", 7) == 0) {
                    return 1;
                }
                p++;
            }
        }
        if (!line_end) {
            break;
        }
        cursor = line_end + 1;
    }
    return 0;
}

/* Compose the ini PHP is started with: defaults, then the host's lines.
 *
 * `html_errors=0` is here for a different reason from the rest. HTML error
 * markup in a response body is a web-SAPI convention, and a host may be serving
 * JSON, an API, or a worker lane; the HTML wrapper turns a one-line warning into
 * `<br />\n<b>Warning</b>: ...`, which no machine-readable consumer wants. A
 * host that serves HTML pages can turn it back on in one line.
 *
 * There is deliberately no `log_errors_max_len` here: 8.5 no longer has that
 * directive (`UPGRADING` drops it with the rest of the truncating log path), so
 * seeding it would be a line that looks like a fix and is silently ignored.
 * Returns 0, or -1 if the result does not fit. */
static int build_effective_ini(void) {
    size_t defaults_len = strlen(VPHP_INI_DEFAULTS);
    if (defaults_len + g_ini_len + 1 > sizeof(g_ini_effective)) {
        set_last_error("php.ini override is too large once the SAPI's own defaults are added");
        return -1;
    }
    memcpy(g_ini_effective, VPHP_INI_DEFAULTS, defaults_len);
    if (g_ini_len > 0) {
        memcpy(g_ini_effective + defaults_len, g_ini, g_ini_len);
    }
    size_t len = defaults_len + g_ini_len;
    /* PHP requires every line to end with a newline. Our defaults already do, but
     * a host's last line may not. */
    if (len > 0 && g_ini_effective[len - 1] != '\n') {
        if (len + 2 > sizeof(g_ini_effective)) {
            set_last_error("php.ini override is too large once the SAPI's own defaults are added");
            return -1;
        }
        g_ini_effective[len++] = '\n';
    }
    g_ini_effective[len] = '\0';
    /* **OPcache, when it is a shared extension and the host has not already loaded it.** PHP 8.3
     * and 8.4 build OPcache shared, so without a `zend_extension` line the engine has no
     * accelerator at all -- `opcache_get_status()` and `opcache_is_script_cached()` are
     * undefined, and every script is compiled from source per request. PHP 8.5 has it builtin and
     * warns about a `zend_extension` line for it, which `find_opcache_extension` rules out by
     * returning nothing when the file is absent. The line goes after the host's own, so a host
     * that loads OPcache itself (with its own path or `zend_extension=opcache`) still wins and
     * there is no duplicate. */
    if (!host_loads_opcache()) {
        char opcache_path[4096];
        if (find_opcache_extension(opcache_path, sizeof(opcache_path)) > 0) {
            int n = snprintf(g_ini_effective + len, sizeof(g_ini_effective) - len,
                             "zend_extension=%s\n", opcache_path);
            if (n < 0 || (size_t)n >= sizeof(g_ini_effective) - len) {
                g_ini_effective[len] = '\0';
            }
        }
    }
    return 0;
}

/* ---------------------------------------------- SQLite memory statistics, off
 *
 * **`pdo_sqlite` and `ext/sqlite3` run on an SQLite built with its stock default
 * `SQLITE_DEFAULT_MEMSTATUS=1`, so every `sqlite3_malloc()`/`sqlite3_free()` takes one
 * process-wide mutex (`SQLITE_MUTEX_STATIC_MEM`) to update the memory statistics.** Under
 * php-fpm or prefork each worker is a process and the mutex is never contended; here every
 * PHP lane thread in the process shares it, and a query that allocates a few hundred times
 * serialises on it. Measured on the ZTS arm, 12 lanes, one SQLite-backed page: 7,554 rps
 * with the statistics on and 12,200 with them off — where the NTS prefork arm (a process per
 * worker) ran 12,126 and ePHPm, which switches the same statistics off in its own wrapper,
 * 13,027.
 *
 * `SQLITE_CONFIG_MEMSTATUS = 0` turns the bookkeeping off. Nothing PHP exposes reads it:
 * `sqlite3_memory_used()`/`sqlite3_memory_highwater()` would report 0 and
 * `sqlite3_soft_heap_limit64()` would stop being enforced, and neither extension calls them.
 * `sqlite3_config()` only works before the library initializes (it returns `SQLITE_MISUSE`
 * afterwards), which happens lazily on the first `sqlite3_open*()`. Engine startup, before
 * `php_module_startup()`, is the earliest point every entry point passes through and the
 * process has not opened a SQLite handle yet: nothing in the shim, the host, or PHP's
 * `MINIT`s touches SQLite before then (neither extension calls `sqlite3_initialize()` in its
 * `MINIT`; `sqlite3_threadsafe()` and `sqlite3_libversion()` do not initialize either).
 *
 * **`dlsym(RTLD_DEFAULT, ...)`, not a linked call.** The loadable module does not link SQLite
 * at all — `libphp.so` does, and the host `dlopen`s the module with `RTLD_GLOBAL`, which puts
 * the engine's `libsqlite3.so.0` in the global symbol scope. Linking `-lsqlite3` here would
 * add a second dependency on whatever that resolves to on the build machine, which could be
 * a different library from the one `pdo_sqlite` actually runs on.
 *
 * **Only where SQLite is part of the engine.** On the Windows shared builds `pdo_sqlite` and
 * `sqlite3` are DLLs loaded through `extension=`, each linking its own SQLite, so there is
 * nothing in this process to tune when the engine starts; the tuning is compiled out there
 * and the outcome stays -1.
 *
 * `HAVE_SQLITE3_CLOSE_V2` is `pdo_sqlite`'s own configure probe of the library it linked
 * (`ext/pdo_sqlite/config.m4`), so it says "SQLite is compiled into this engine" without
 * depending on the optional `ext/sqlite3` extension, whose define is `HAVE_SQLITE3`. */
#if !defined(_WIN32) && defined(HAVE_SQLITE3_CLOSE_V2) \
    && !defined(COMPILE_DL_PDO_SQLITE) && !defined(COMPILE_DL_SQLITE3)
#  define VPHP_TUNE_SQLITE 1
#endif

/* `SQLITE_CONFIG_MEMSTATUS` from sqlite3.h: stable ABI, 9 since SQLite 3.6. Written out
 * because the SDK ships the library without sqlite3.h. */
#define VPHP_SQLITE_CONFIG_MEMSTATUS 9

/* Result of the `sqlite3_config(SQLITE_CONFIG_MEMSTATUS, 0)` call made before module
 * startup: 0 (`SQLITE_OK`) when the statistics were turned off, a positive SQLite error code
 * when the call was refused (21 = `SQLITE_MISUSE`: SQLite was initialized first), -1 when it
 * has not run or this build has no SQLite inside the engine. */
static int g_sqlite_memstatus_rc = -1;

static void vphp_tune_sqlite(void) {
#ifdef VPHP_TUNE_SQLITE
    if (g_sqlite_memstatus_rc == 0) {
        /* Already off for this process. SQLite is never shut down while the process lives, so a
         * second engine start in the same process (tests/restart.rs does exactly that) would be
         * refused with SQLITE_MISUSE although the setting still holds. */
        return;
    }
    typedef int (*vphp_sqlite3_config)(int, ...);
    /* POSIX sanctions the cast through the `dlsym` result rather than a union. */
    vphp_sqlite3_config config =
        (vphp_sqlite3_config)dlsym(RTLD_DEFAULT, "sqlite3_config");
    if (!config) {
        return;
    }
    g_sqlite_memstatus_rc = config(VPHP_SQLITE_CONFIG_MEMSTATUS, 0);
#endif
}

/* Record one line PHP produced outside a request, and forward it to the sink.
 *
 * Allocation is `malloc`/`realloc` rather than the engine's allocator on
 * purpose: the interesting messages arrive during module startup, when the
 * engine's allocator is mid-initialisation, and again during MSHUTDOWN, after
 * modules have been torn down. Both are exactly where `emalloc` is not safe to
 * call.
 *
 * A failure to grow the buffer is silent: this is a diagnostic path, and losing
 * a line is better than bailing out inside PHP's own error reporting. */
static void lifecycle_record(const char *line) {
    if (!line) {
        return;
    }
    size_t len = strlen(line);
    if (g_lifecycle_len + len + 2 > g_lifecycle_cap) {
        size_t cap = g_lifecycle_cap ? g_lifecycle_cap : 512;
        while (cap < g_lifecycle_len + len + 2) {
            if (cap > SIZE_MAX / 2) {
                return;
            }
            cap *= 2;
        }
        char *grown = realloc(g_lifecycle, cap);
        if (!grown) {
            return;
        }
        g_lifecycle = grown;
        g_lifecycle_cap = cap;
    }
    memcpy(g_lifecycle + g_lifecycle_len, line, len);
    g_lifecycle_len += len;
    g_lifecycle[g_lifecycle_len++] = '\n';
}

/* Append one line to the lifecycle report.
 *
 * Same allocator and same reasoning as lifecycle_record: the interesting moments
 * are before the engine's allocator exists and after it is gone.
 *
 * Deliberately never cleared, and never forwarded to the host's log sink. The sink
 * belongs to PHP's error stream; this is the engine's own record, read explicitly
 * with vphp_lifecycle_report. A host that wants it in its log has the string. */
static void report(const char *format, ...) {
    char line[512];
    va_list args;
    va_start(args, format);
    int written = vsnprintf(line, sizeof(line), format, args);
    va_end(args);
    if (written <= 0) {
        return;
    }
    size_t len = (size_t)written < sizeof(line) ? (size_t)written : sizeof(line) - 1;

    if (g_report_len + len + 2 > g_report_cap) {
        size_t cap = g_report_cap ? g_report_cap : 1024;
        while (cap < g_report_len + len + 2) {
            if (cap > SIZE_MAX / 2) {
                return;
            }
            cap *= 2;
        }
        char *grown = realloc(g_report, cap);
        if (!grown) {
            return;
        }
        g_report = grown;
        g_report_cap = cap;
    }
    memcpy(g_report + g_report_len, line, len);
    g_report_len += len;
    g_report[g_report_len++] = '\n';
}

/* How many modules the engine registered.
 *
 * Read during startup, while the registry is intact, and stored so a *stop* can
 * report it without touching a hash that is already being destroyed. */
static size_t g_module_count;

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
    if (g_body_source && g_body_source->read_body) {
        if (g_body_error != 0) {
            return 0;
        }
        size_t total = 0;
        while (total < count) {
            long n = g_body_source->read_body(buffer + total, count - total,
                                              g_body_source->context);
            if (n > 0) {
                total += (size_t)n;
                continue;
            }
            if (n < 0) {
                g_body_error = (int)n;
            }
            break;
        }
        return total;
    }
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
 * Must not call back into PHP and must not unwind.
 *
 * # Which buffer a line belongs to
 *
 * Both buffers exist because both are needed, and the split is the engine's own
 * boundary rather than a choice:
 *
 *   - **Inside a request** the line is part of that request's answer, so it goes
 *     to `g_log` and `vphp_request_log` reports it. That is `log_errors=On` in
 *     php-fpm, and a host that wants to show "this page logged a warning" needs
 *     it per answer.
 *   - **Outside one** -- module startup, a shared extension that would not load,
 *     MSHUTDOWN -- there is no request to attach it to. Before this buffer
 *     existed those lines reached the host's sink and then vanished, so an
 *     extension that failed to load was diagnosable only from a sink the host
 *     happened to install. They now land in `g_lifecycle`, which
 *     `vphp_lifecycle_log` reports for the process's life.
 *
 * The sink is called either way, so a host with its own logging is unaffected. */
static void vphp_log_message(const char *message, int syslog_type_int) {
    (void)syslog_type_int;
    if (!message) {
        return;
    }
    if (g_log_sink) {
        g_log_sink(message, strlen(message));
    }
    if (!g_request_active) {
        lifecycle_record(message);
        return;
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
    /* **`fastcgi`, not `volucer`.** OPcache's `accel_find_sapi()` (ext/opcache/ZendAccelerator.c)
     * allows only a fixed list of SAPI names -- `apache`, `fastcgi`, `cli-server`, `cgi-fcgi`,
     * `fpm-fcgi`, `apache2handler`, `litespeed`, `uwsgi`, `fuzzer`, `frankenphp`, `ngx-php` --
     * plus `cli`/`phpdbg` with `opcache.enable_cli=1`, and it compares `sapi_module.name` with
     * `strcmp`. A name outside that list leaves the extension loaded but `accel_startup_ok` false:
     * `opcache_get_status()` returns false and every script is recompiled per request. Measured on
     * PHP 8.3.38: with `volucer` OPcache refused to start with "Opcode Caching is only supported in
     * Apache, FPM, FastCGI, ..."; with `fastcgi` the serve suite's OPcache assertions pass.
     *
     * PHP 8.5 dropped the allowlist entirely (only `cli`/`phpdbg` are special-cased there), so this
     * name matters for 8.3 and 8.4 and is harmless on 8.5. `fastcgi` is chosen over `apache`
     * because neither is special-cased anywhere else in the tree -- grep of 8.3.38, 8.4.24 and
     * 8.5.13 finds no `sapi_module.name` comparison against either name outside OPcache's list --
     * and a `php-fastcgi.ini` in a searched directory (cwd included) is a real, harmless php.ini
     * candidate, while `apache` would misreport `PHP_SAPI` as an Apache module name.
     *
     * The pretty name stays ours: it is what `phpinfo()` prints as "Server API". */
    "fastcgi",                     /* name */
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
#if PHP_VERSION_ID >= 80500
    /* **`pre_request_init` exists in 8.5's `sapi_module_struct` and not in 8.3/8.4's.** MSVC
     * rejects an initialiser with one element too many (`C2078`), which is how this was found:
     * the struct had it unconditionally, so a Windows 8.3 build failed while Linux only warned
     * (`-Wexcess-initializers` is off with `-W0`). Guarding it is the only portable spelling. */
    NULL                           /* pre_request_init */
#endif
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

VPHP_API int vphp_sqlite_memstatus_result(void) {
    return g_sqlite_memstatus_rc;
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

/* Defined in the worker-mode section at the end of this file. Declared here
 * because `php_module_startup()` needs it, and passing it as `additional_module`
 * is what gives the worker surface's MINIT its required module context. */
static zend_module_entry vphp_worker_module_entry;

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

    /* **The SAPI's defaults go first and the host's lines second**, because the
     * last occurrence of a directive wins within `ini_entries`. This is also the
     * one place they can be set: `php_init_config()` reads `sapi_module.ini_entries`
     * at the end of module startup, and these are PHP_INI_SYSTEM directives.
     * See VPHP_INI_DEFAULTS for the measurements behind each line. */
    if (build_effective_ini() != 0) {
        return -1;
    }
    g_sapi_module.ini_entries = g_ini_effective;

    /* The one call whose failure leaves a half-initialised engine behind.
     *
     * `additional_module` is the worker surface: its MINIT registers
     * \Volucer\Worker\Envelope and its function table holds the two namespaced
     * functions. Passing it here rather than registering them afterwards is not
     * a preference — MINIT needs EG(current_module) to be set for the class
     * registration to be legal, and the function table has to be in place before
     * zend_startup() freezes GLOBAL_FUNCTION_TABLE, or no lane thread would ever
     * see them.
     *
     * Deliberately NOT wrapped in zend_first_try / zend_try, and the reason is a
     * measured heap-corrupting bug rather than a style choice.
     *
     * `zend_try` expands to `EG(bailout) = &__bailout`, and before this call the
     * executor globals have no storage: `executor_globals_offset` is still 0,
     * because zend_startup() -- which runs *inside* php_module_startup() -- is what
     * calls ts_allocate_fast_id for it. With the offset 0, EG(v) resolves to
     * `(char *)tsrm_get_ls_cache() + 0 + offsetof(executor_globals, v)`, i.e. it
     * points into whichever globals struct happens to own TSRM's fast storage from
     * address 0 -- here the SAPI globals, which are allocated first.
     *
     * The arithmetic, measured against these headers rather than assumed:
     * `offsetof(zend_executor_globals, bailout)` is 416, and
     * `sapi_globals_offset + offsetof(sapi_globals_struct, known_post_content_types)
     * + 8` is `32 + 376 + 8` = 416 as well. So `EG(bailout) = &__bailout` wrote a
     * stack pointer over `SG(known_post_content_types).u.flags` and `.nTableMask`.
     * Nothing else in the hash was touched -- gc, arData, nTableSize, nNumUsed and
     * pDestructor all stayed correct -- so only the two fields that index it were
     * wrong. Two failures followed, and both were real:
     *
     *   - any request carrying a content type aborted the process inside
     *     zend_hash_str_find_bucket, reached from sapi_read_post_data, because the
     *     corrupted mask indexes arData wildly out of range;
     *   - sapi_shutdown() aborted at exit, because its only ZTS work is
     *     ts_free_id(sapi_globals_id), whose destructor calls zend_hash_destroy on
     *     that same hash, which frees `arData - HT_HASH_SIZE(nTableMask)`.
     *
     * Both looked like unrelated engine bugs and neither is. It only ever reached
     * the first thread to run code, which is why a suite whose requests all ran on
     * pooled threads passed while the same request crashed on the thread that
     * started the engine -- the single most misleading fact in the investigation.
     *
     * The `zend_catch` this used to have could not have helped anyway: it restored
     * `EG(bailout)` through the same wrong pointer and then read `__orig_bailout`
     * from wherever that landed. PHP's own SAPIs never guard this call (see
     * php_embed.c and php-cli), which is the other half of why the shape was
     * wrong.
     *
     * So the startup call runs bare. That costs nothing: a bailout during module
     * startup is fatal by definition (the MINITs have already run), the process
     * could not recover a half-initialised engine anyway, and this is the one place
     * where taking the guard is what corrupts memory.
     *
     * zend_try is safe once the engine is up, and every later use in this file --
     * the warm-up request below, request setup, shutdown -- is after zend_startup()
     * has allocated the offset. */

    /* Before any MINIT runs: pdo_sqlite/sqlite3 are built into the engine and would
     * otherwise initialize SQLite on the first open, after which the tunable is gone.
     * See vphp_tune_sqlite(). */
    vphp_tune_sqlite();

    zend_result rc = php_module_startup(&g_sapi_module, &vphp_worker_module_entry);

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
#ifdef ZTS
#else
    /* Recorded here, once, on the thread that started the engine: it is the only thread an NTS
     * engine will ever accept. */
    g_engine_owner_thread = vphp_thread_identity();
#endif
#ifndef _WIN32
    /* Which process started the engine, so `vphp_adopt_after_fork()` can refuse the parent. Set
     * after a successful startup rather than before, so a failed start leaves no pid claiming an
     * engine that does not exist. */
    g_engine_parent_pid = (long)getpid();
    g_engine_adopter_pid = 0;
#endif
    g_engine_inherited = 0;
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

    /* Last, and only on the success path: the registry is complete now and the
     * caller still holds the engine lock. See the note on vphp_missing_extensions
     * for why the answer is snapshotted rather than read live by the host. */
    snapshot_missing_extensions();

    /* The module count is read here for the same reason: a stop cannot count what
     * it is tearing down. */
    g_module_count = zend_hash_num_elements(&module_registry);
    report("started php %s, module api %d, %s, %u module%s loaded",
           PHP_VERSION,
           ZEND_MODULE_API_NO,
#ifdef ZTS
           "zts",
#else
           "nts",
#endif
           (unsigned)g_module_count,
           g_module_count == 1 ? "" : "s");
#ifdef VPHP_TUNE_SQLITE
    /* Only when the call was made and failed: on success the line is no news, and a
     * diagnostic that fires on a working configuration is one an operator learns to ignore
     * (the same rule the lifecycle log follows). 21 is SQLITE_MISUSE -- something had
     * initialized SQLite before this start. */
    if (g_sqlite_memstatus_rc > 0) {
        report("could not disable SQLite memory statistics (sqlite3_config returned %d)",
               g_sqlite_memstatus_rc);
    }
#endif
    if (g_missing_len > 0) {
        /* One line per declared-and-absent extension, so the report is greppable
         * rather than a sentence to parse. */
        const char *cursor = g_missing;
        while (*cursor) {
            const char *end = strchr(cursor, '\n');
            size_t len = end ? (size_t)(end - cursor) : strlen(cursor);
            report("declared extension did not load: %.*s", (int)len, cursor);
            if (!end) {
                break;
            }
            cursor = end + 1;
        }
    }

    return VPHP_OK;
}

VPHP_API void vphp_engine_stop(void) {
    if (!g_engine_running) {
        /* Reported rather than silent: "you asked me to stop and nothing was
         * running" is a fact about the caller, and a supervisor that restarted an
         * engine it thought was live needs to know the difference. */
        report("stop called with no engine running");
        return;
    }
    /* A request still open on this thread must be closed before the modules
     * go away, or its destructors run against freed module state. */
    if (g_request_active) {
        report("stop closing a request that was still open on the engine thread");
        zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
        g_request_active = 0;
    }
    /* The shutdown phases are each guarded, and a bailout inside one used to
     * disappear completely -- zend_catch restores the jump buffer and falls
     * through. Recording that it happened is the difference between "the stop
     * completed" and "the stop completed, but a module bailed out on the way", and
     * the second is worth knowing because the modules after it never ran. */
    int modules_clean = 1;
    zend_try { php_module_shutdown(); } zend_catch { modules_clean = 0; } zend_end_try();

    /* Safe now, and it was never the bug.
     *
     * This call used to abort the process, and the stack blamed it:
     *
     *   RtlFreeHeap <- free_base <- zend_hash_destroy <- ts_free_id
     *     <- sapi_shutdown <- vphp_engine_stop
     *
     * `sapi_shutdown()`'s only ZTS work is `ts_free_id(sapi_globals_id)`, whose
     * destructor destroys `SG(known_post_content_types)`; `zend_hash_destroy`
     * frees `arData - HT_HASH_SIZE(nTableMask)`, so a corrupt mask hands free() a
     * garbage pointer. The mask *was* corrupt, but the corruption happened during
     * module startup and had nothing to do with shutdown: `zend_first_try` around
     * `php_module_startup()` resolved `EG(bailout)` through an
     * `executor_globals_offset` that was still 0 and wrote a stack pointer over
     * `SG(known_post_content_types).u.flags` and `.nTableMask`. That is fixed
     * where it happened -- see the long note in `engine_start_locked()` -- and
     * this call is correct, and required to release the TSRM storage, once the
     * hash is intact.
     *
     * The order matches PHP's own php_embed_shutdown() and php-cli: modules
     * first, then the SAPI. */
    zend_try { sapi_shutdown(); } zend_catch { } zend_end_try();

    g_engine_running = 0;
    /* **Both of these are what make a restart safe, and neither was here.**
     *
     * `g_engine_thread` said "this thread is still registered with TSRM", which is only true
     * while an engine exists. Left set, a second `Engine::start()` skipped its own
     * registration and inherited a dead flag -- and, worse, kept its deadline slot pointing at
     * the freed executor globals of the engine just stopped. Measured as an intermittent macOS
     * crash inside an otherwise unrelated test: a stale pointer is only visible when something
     * happens to be armed. */
    g_engine_thread = 0;
#ifndef ZTS
    g_engine_owner_thread = 0;
#endif
    /* Any child forked from this engine inherited the engine as its own, so it must not try to
     * hand it back to whoever forked it. Cleared here as well as in `vphp_adopt_after_fork()`,
     * because a fork taken *after* a stop would otherwise let the child believe it still has a
     * parent to skip on the way down. */
    g_engine_inherited = 0;
    g_attached = 0;
    vphp_deadline_release_all();

    /* **This call is what makes a second engine start possible, and its absence was the macOS
     * restart use-after-free.**
     *
     * `php_module_shutdown()` ends with `zend_ini_global_shutdown()`, which destroys and frees
     * `registered_zend_ini_directives` ([zend_ini.c:30](Zend/zend_ini.c)). Nothing re-creates it
     * except `zend_ini_startup()`, and that is only ever called from `zend_startup()`, which a
     * second `php_module_startup()` never reaches: both guard on `module_initialized`, which
     * `php_module_shutdown()` has already cleared, so the second startup skips the whole
     * zend_startup body -- ini startup included.
     *
     * What does still run is TSRM's thread-end handler. `zend_startup()` registers
     * `zend_new_thread_end_handler` and `ts_resource_ex()` calls it whenever a thread is
     * allocated ([TSRM.c:411](TSRM/TSRM.c)), so the second `php_tsrm_startup()`'s own
     * `ts_resource(0)` reaches `zend_copy_ini_directives()`, which reads
     * `registered_zend_ini_directives->nNumOfElements` ([zend_ini.c:170](Zend/zend_ini.c)) out of
     * the block the first shutdown freed. Under `MallocScribble` that element count is
     * `0x55555555`, and `zend_hash_init` reports it as
     * `Possible integer overflow in memory allocation (1431655765 * 32 + 32)`. The stack, from
     * `experiments/macos/repro-abort-stack.c`, which contains no Volucer code:
     *
     *   php_embed_init <- php_tsrm_startup <- ts_resource_ex <- zend_new_thread_end_handler
     *     <- zend_copy_ini_directives <- _zend_hash_init <- zend_mm_panic <- abort
     *
     * `tsrm_shutdown()` is what clears the handler, because it NULLs both
     * `tsrm_new_thread_begin_handler` and `tsrm_new_thread_end_handler` ([TSRM.c:229](TSRM/TSRM.c)).
     * It also resets `tsrm_startup`'s `is_thread_shutdown` latch, so the next `tsrm_startup()`
     * is a real startup rather than a no-op -- the opposite of the one-way latch this file
     * previously assumed.
     *
     * `PHP` gets this right by construction: `php_embed_shutdown()` is
     * `php_request_shutdown()`, `php_module_shutdown()`, `sapi_shutdown()`, `tsrm_shutdown()`
     * ([php_embed.c:251](sapi/embed/php_embed.c)), and `repro-embed-restart.c` shows two full
     * `php_embed_init`/`php_embed_shutdown` cycles completing on macOS under `MallocScribble`.
     * Dropping the last step is the only difference, so it is the only thing that was wrong.
     *
     * Safe here, and the precondition is the one this function already documents: every lane has
     * detached, so this thread is the last entry in TSRM's table and the only one whose storage
     * `ts_free_resources` walks. */
#ifdef ZTS
    tsrm_shutdown();
#endif

    report("stopped php %s, %u module%s shut down%s",
           PHP_VERSION,
           (unsigned)g_module_count,
           g_module_count == 1 ? "" : "s",
           modules_clean ? "" : " with a bailout during module shutdown, so later modules never ran");
    g_module_count = 0;
}

/* ------------------------------------------------------------ thread state */

VPHP_API int vphp_thread_attach(void) {
    if (!g_engine_running) {
        return VPHP_NO_ENGINE;
    }
#ifndef _WIN32
    /* A child forked from a booted engine must adopt before it serves anything, and this is where
     * that is enforced rather than documented.
     *
     * The reason differs by model but the refusal is the same. Under NTS the child's thread has its
     * own identity, so without adoption the guard below would refuse the only thread the process
     * has. Under ZTS the child inherited a thread table describing threads it does not own, which
     * adoption cannot repair -- so `vphp_adopt_after_fork()` refuses there and this refuses here,
     * both naming the model.
     *
     * Checked by pid rather than by a flag so a *grand*child also has to adopt: `fork()` inside a
     * child copies the flag, but the TSRM registration (or the NTS owner identity) adoption installs
     * belonged to the child. */
    if (g_engine_inherited && (long)getpid() != g_engine_adopter_pid) {
        set_last_error(
            "this process was forked from one with a running PHP engine and has not adopted it; "
            "call vphp_adopt_after_fork() in the child before attaching a thread");
        return VPHP_STARTUP_FAILED;
    }
#endif
    if (g_attached) {
        /* Already attached in this engine's lifetime. The engine thread reaches here because
         * `engine_start_locked()` sets `g_attached` itself, and it may still hold a slot from this
         * engine -- vphp_deadline_release_all() clears that at stop, so a second call re-registers
         * on the new engine and an ordinary repeat does nothing. */
        if (vphp_deadline_register() != 0) {
            /* **Under NTS this branch is the whole safety rule, and it used to report success.**
             * `g_attached` is not thread-local in an NTS build (`ZEND_TLS` is plain `static`), so
             * a second thread arrives here seeing the *first* thread's `1`. Returning VPHP_OK
             * would hand back a lane that shares one executor, one output buffer and one set of
             * `SG()` values with every other lane -- responses that are occasionally another
             * request's body, intermittently, under load. There is no second TSRM slot to take and
             * no second interpreter to give it, so the honest answer is that this engine cannot
             * serve two threads. Refusing here is what turns that into a startup error a host can
             * report instead of a corruption it cannot.
             *
             * `g_engine_thread` is the one exception and it is not a loophole: it is set only by
             * `engine_start_locked()` on the thread that started the engine, which is the thread
             * that legitimately owns the only interpreter. Every real NTS host attaches from
             * exactly that thread, so refusing it would refuse every legitimate use. */
#ifndef ZTS
            if (!g_engine_thread || vphp_thread_identity() != g_engine_owner_thread) {
                set_last_error(
                    "a non-thread-safe PHP engine serves exactly one thread, and this one is "
                    "already attached; build the engine with --enable-zts to serve concurrent "
                    "lanes, or run one process per lane");
                return VPHP_THREAD_TAKEN;
            }
#else
            if (g_deadline_slot < 0) {
                if (vphp_deadline_register() != 0) {
                    set_last_error("no deadline slot left; raise VPHP_MAX_ENGINE_THREADS");
                    return VPHP_STARTUP_FAILED;
                }
            }
#endif
        }
        return VPHP_OK;
    }
    /* The engine thread was registered by php_tsrm_startup(); calling
     * ts_resource() again is harmless but redundant. */
    if (g_engine_thread) {
        /* The engine thread serves no request; the deadline slot exists so that a deadline armed
         * on it is never mistaken for another thread's. An NTS build has no such confusion to
         * avoid (one interpreter, one thread), so it records nothing. */
#ifdef ZTS
        if (vphp_deadline_register() != 0) {
            set_last_error("no deadline slot left; raise VPHP_MAX_ENGINE_THREADS");
            return VPHP_STARTUP_FAILED;
        }
#endif
        g_attached = 1;
        return VPHP_OK;
    }
#ifdef ZTS
    /* Idempotent: a thread that is already registered gets its existing slot.
     * This is the call that gives the thread its own EG()/PG()/SG() copies. */
    ts_resource(0);
    /* Only after ts_resource(): the slot stores &EG(), which is this thread's copy. */
    if (vphp_deadline_register() != 0) {
        set_last_error("no deadline slot left; raise VPHP_MAX_ENGINE_THREADS");
        return VPHP_STARTUP_FAILED;
    }
#else
    /* Nothing to register: an NTS engine has one set of globals and this is the one thread that
     * owns them. `vphp_deadline_register` would refuse anyway, which is why it is not called. */
#endif
    g_attached = 1;
    return VPHP_OK;
}

/* Adopt an engine inherited through `fork()`.
 *
 * **What this actually repairs, and when it is needed.**
 *
 * The engine records ownership two ways: the thread identity that is allowed to attach (NTS), and the
 * per-lane state of whatever request was in flight. A `fork()` on the engine's own thread inherits
 * both correctly -- `pthread_self()` is the address of the thread descriptor, and `fork()` makes the
 * caller the only thread in the child, so the child's thread has the *same* identity the parent
 * recorded. Measured: the `serve` suite passes with this call removed, because `--serve` forks on the
 * thread that booted the engine.
 *
 * A fork on **any other** thread inherits a different identity, so `vphp_thread_attach()` refuses
 * (`VPHP_THREAD_TAKEN`) and the child can serve nothing. That is the case this exists for, and
 * `vphp_thread_attach` names this function in its refusal so a host that hits it knows what to add.
 * Discarding the output buffers matters for the same shape of mistake: a child forked while a request
 * was in flight would otherwise append its first response to the parent's half-finished one.
 *
 * # Why ZTS is refused rather than supported
 *
 * Under ZTS the child inherits TSRM's thread table mid-life: a mutex-guarded structure describing
 * every parent thread, each entry pointing at globals the child does not own, plus a thread-local
 * that still holds the *parent's* entry. `ts_resource()` would therefore return the parent's
 * storage through copy-on-write rather than register anything, and any table mutex the parent held
 * at the moment of the fork stays held forever in the child.
 *
 * That can be papered over, and doing so would be a claim nobody has measured. It is also not
 * needed: a ZTS engine already serves many lanes in one process, so forking it buys nothing that
 * `Engine::attach()` on a second thread does not. So the honest answer is a refusal that names the
 * model, and the caller's response is to use the NTS engine this whole mode exists for.
 *
 * # What a caller must do
 *
 * Call it in the child, once, before serving anything, and nowhere else.
 *
 * Returns VPHP_OK, or:
 *  - `VPHP_NO_ENGINE` when no engine is running to adopt,
 *  - `VPHP_STARTUP_FAILED` in the parent process, which has nothing to adopt,
 *  - `VPHP_STARTUP_FAILED` under ZTS, for the reason above. */
VPHP_API int vphp_adopt_after_fork(void) {
#if defined(_WIN32)
    set_last_error("fork() does not exist on this platform, so there is no engine to adopt");
    return VPHP_STARTUP_FAILED;
#elif defined(ZTS)
    set_last_error(
        "a thread-safe engine is not adopted after fork(): TSRM's inherited thread table describes "
        "the parent's threads, and its mutexes are held by threads the child does not have. Use the "
        "NTS engine for a forking host, or serve several lanes in one process with "
        "Engine::attach()");
    return VPHP_STARTUP_FAILED;
#else
    long pid = (long)getpid();
    if (pid == g_engine_parent_pid) {
        set_last_error(
            "vphp_adopt_after_fork() is for a forked child; this process is the one that started "
            "the engine");
        return VPHP_STARTUP_FAILED;
    }
    if (!g_engine_running) {
        return VPHP_NO_ENGINE;
    }
    g_engine_adopter_pid = pid;
    g_engine_inherited = 1;

    /* The child's only thread becomes the engine's one thread. The parent's `g_engine_thread` is
     * deliberately not inherited: it answers a question about the parent. */
    g_engine_thread = 0;
    g_attached = 0;

    /* Nothing about the parent's in-flight request is true here. */
    g_request_active = 0;
    free(g_output);  g_output  = NULL; g_output_len  = g_output_cap  = 0;
    free(g_headers); g_headers = NULL; g_headers_len = g_headers_cap = 0;
    free(g_spans);   g_spans   = NULL; g_span_count = g_span_cap = 0;
    free(g_log);     g_log     = NULL; g_log_len     = g_log_cap     = 0;

    g_engine_owner_thread = vphp_thread_identity();
    g_engine_thread = 1;
    g_attached = 1;
    /* The engine computed its stack limit when `php_module_startup()` ran, on the manager's main
     * thread. This thread has its own stack: forked as a thread of the manager it inherits the
     * *parent's* stack identity, and a thread created in the child (the worker's lane) has a
     * different one entirely. Left alone, the limit describes a stack this thread is not on, and
     * every compilation fails with "Maximum call stack size reached" — observed on the prefork
     * path. Recomputing here is the same call `zend_new_thread_end_handler` makes when PHP starts
     * a thread of its own. */
    zend_call_stack_init();
    return VPHP_OK;
#endif
}

VPHP_API void vphp_thread_detach(void) {
    if (!g_attached) {
        return;
    }
    if (g_request_active) {
        zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
        g_request_active = 0;
    }

    /* Before anything else: the monitor holds &EG() for this thread, and touching it
     * after TSRM frees the globals is a write into freed memory. Disarming is also what
     * stops a deadline from firing into a thread that no longer exists. */
    vphp_deadline_unregister();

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
    g_body_error = 0;

    /* vphp_execute_streaming() set the source before this call; only a buffered
     * request clears it. (vphp_request_finish() clears it after a streamed one.) */
    if (!info->body_streamed) {
        g_body_source = NULL;
    }
    g_body = info->body_streamed ? NULL : info->body;
    g_body_len = info->body_streamed ? 0 : (info->body ? info->body_len : 0);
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
    SG(request_info).content_length = (zend_long)(
        info->body_streamed
            ? (info->content_length >= 0 ? info->content_length : 0)
            : g_body_len);
    SG(request_info).path_translated = (char *)info->path_translated;
    SG(request_info).proto_num = 1001; /* HTTP/1.1 */

    /* An HTTP request has no argv. PHP derives $argv from the query string
     * when argc is 0, which is exactly what php-fpm does. */
    SG(request_info).argc = 0;
    SG(request_info).argv = NULL;

    /* Only a request that actually carries a body may have PHP parse one.
     * Leaving the marker set on a bodyless request makes sapi_deactivate()
     * try to drain a body that does not exist.
     *
     * With the marker set, `php_request_startup()` reaches
     * `sapi_read_post_data()`, which looks the content type up in
     * `SG(known_post_content_types)`. That lookup used to abort the process on
     * any request carrying a content type, while a GET through the same path was
     * fine. The cause was not this marker and not the lookup: the hash's
     * `nTableMask` was being overwritten during module startup, and the fix is
     * where that happened -- see `engine_start_locked()`. Verified both ways:
     * with the old startup guard the POST aborts, without it the same POST
     * returns `$_POST` and `php://input` intact. */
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

    /* The streamed body failed while PHP was starting the request (rfc1867's
     * multipart parse or the standard form reader). Tear it down and report
     * the error rather than running the application on a truncated body. */
    if (g_body_error != 0) {
        zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
        g_request_active = 0;
        return VPHP_BODY_ERROR;
    }

    /* php_request_startup() does not reset these on this path, so an explicit
     * status or a sent-headers flag from the previous request on this thread
     * leaks into this one -- a handler returning 200 would report the previous
     * request's 201, or a previous fatal's 500. */
    SG(sapi_headers).http_response_code = 200;
    SG(headers_sent) = 0;
    SG(request_info).no_headers = 0;

    /* Arm this thread's deadline. Two mechanisms, chosen once at compile time (see the note
     * above the deadline machinery):
     *
     *   - `VPHP_DEADLINE_MONITOR` (ZTS on macOS/Windows): the deadline is recorded for the
     *     monitor, and PHP's own timer is kept off -- the INI directive is written as 0 (it is
     *     a shared table on those platforms, so the request's own value would describe every
     *     lane) and then whatever a host ini or the handler armed is cleared.
     *   - otherwise (ZTS with PHP's per-thread POSIX timer on Linux/FreeBSD, or NTS):
     *     `vphp_arm_deadline` arms PHP's own timer, mirroring the request's budget into the
     *     (per-thread under ZTS) `max_execution_time` entry so `ini_get()` reports what is
     *     enforced. */
#ifdef VPHP_DEADLINE_MONITOR
    if (info->timeout_seconds > 0) {
        static const char zero[] = "0";
        vphp_lock_ini();
        zend_try {
            zend_string *key = zend_string_init(ZEND_STRL("max_execution_time"), 0);
            zend_alter_ini_entry_chars(key, zero, sizeof(zero) - 1,
                                       ZEND_INI_USER, ZEND_INI_STAGE_RUNTIME);
            zend_string_release(key);
        } zend_end_try();
        vphp_unlock_ini();
        /* The write above arms a zero-length timer through `OnUpdateTimeout`, and a host whose
         * own ini said something else would have armed a real one: clear it, then arm the
         * deadline the monitor enforces. */
        vphp_disarm_php_timer();
        vphp_arm_deadline(info->timeout_seconds);
    } else {
        /* No deadline: this thread must have PHP's timer off, or a neighbour's arming would
         * arrive here. */
        vphp_disarm_php_timer();
    }
#else
    vphp_arm_deadline(info->timeout_seconds);
#endif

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
    /* **Monitor builds only, and the `#ifdef` is load-bearing rather than tidy.** On those,
     * PHP's timer must stay off because the shim's monitor owns the budget (a neighbour's
     * `setitimer` would otherwise cancel or misdeliver it). Where PHP has per-thread timers,
     * and under NTS, the budget *is* PHP's timer -- which `vphp_request_begin` armed from the
     * request's own `max_execution_time` -- and disarming here would silently remove the only
     * deadline the request has. Measured: with the disarm unconditional, `while (true) { }`
     * under a one-second budget ran forever and the suite hung rather than failing. */
#ifdef VPHP_DEADLINE_MONITOR
    vphp_disarm_php_timer();
#endif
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
    /* Disarm before the request comes down: the deadline belongs to this request, and
     * php_request_shutdown() runs userland shutdown functions that could otherwise
     * consume what is left of it and turn a finished request into a timeout. */
    vphp_arm_deadline(0);
    EG(timeout_seconds) = 0;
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
    g_body_source = NULL;
    g_body_error = 0;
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

VPHP_API int vphp_execute_streaming(const char *filename,
                                    const vphp_request_info *info,
                                    const vphp_body_source *source) {
    if (!source || !source->read_body) {
        set_last_error("vphp_execute_streaming needs a body source");
        return VPHP_STARTUP_FAILED;
    }
    g_body_source = source;
    int rc = vphp_request_begin(info);
    if (rc != VPHP_OK) {
        g_body_source = NULL;
        return rc;
    }
    int outcome = vphp_request_execute(filename);
    if (g_body_error != 0) {
        /* The body failed while the script ran (php://input or a lazy read).
         * The request stays active for the caller to finish, like any other
         * outcome; the error code is reported instead of a normal outcome. */
        return VPHP_BODY_ERROR;
    }
    return outcome;
}

VPHP_API int vphp_body_error_status(void) {
    return g_body_error != 0 ? vphp_body_error_http_status(g_body_error) : 0;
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

VPHP_API const char *vphp_lifecycle_log(size_t *out_len) {
    if (out_len) {
        *out_len = g_lifecycle_len;
    }
    return g_lifecycle;
}

VPHP_API const char *vphp_lifecycle_report(size_t *out_len) {
    if (out_len) {
        *out_len = g_report_len;
    }
    return g_report;
}

/* Lowercase only A-Z, leaving every other byte alone.
 *
 * **Not `c | 0x20`, which is the tempting version and is wrong.** `'_'` is 0x5F
 * and `0x5F | 0x20` is 0x7F, so `volucer_probe` became `volucer\x7fprobe` and
 * the registry lookup missed an extension that had loaded perfectly. Measured by
 * the extension-crash suite, which failed every case with
 * "the host's declared extension volucer\u{7f}probe did not load". */
static char ascii_lower(char c) {
    return (c >= 'A' && c <= 'Z') ? (char)(c - 'A' + 'a') : c;
}

/* Names the host declared with `extension=` that the engine did not register.
 *
 * # Why a registry check rather than the message PHP printed
 *
 * PHP already says what went wrong -- `vphp_lifecycle_log` has the sentence, and
 * for a module-API mismatch it is a good one ("Module compiled with module
 * API=20240924 / PHP compiled with module API=20250925 / These options need to
 * match"). Matching that *text* would be the fragile way to answer the question,
 * because PHP owns the wording and has changed it.
 *
 * `module_registry` is the authoritative answer and it is a hash lookup: if the
 * host wrote `extension=pdo_mysql` and `pdo_mysql` is not in the registry, it did
 * not load, whatever the reason. That covers a missing file, a wrong module API,
 * a wrong build id, and a ZTS/NTS mismatch with one check.
 *
 * # What it deliberately does not check
 *
 * `zend_extension=` (OPcache and friends). A Zend extension registers under its
 * own declared name, not its file name -- measured: `zend_extension=opcache`
 * registers as `Zend OPcache` -- so comparing the ini value against the list
 * would report a false miss for a perfectly good configuration. A false "your
 * extension did not load" is worse than no check, so those are left to the
 * lifecycle log.
 *
 * Returns a newline-joined list, ""-terminated when every declared extension
 * loaded. Parsed from the HOST's lines (`g_ini`) rather than the effective ini,
 * because our own defaults never declare an extension and only the host's do.
 *
 * # Why the snapshot is taken during startup
 *
 * The result is stored in a static and read by the host after `start` returns.
 * `vphp_engine_stop` does **not** take `g_engine_lock` (it is documented as the
 * starting thread's call, after every lane detached), so a host reading live out
 * of `module_registry` could race `php_module_shutdown` destroying that hash.
 *
 * So this is not a live view: `snapshot_missing_extensions` runs at the end of a
 * successful `engine_start_locked`, while the lock is held and while the registry
 * is certainly intact, and this function only copies that finished answer. */
VPHP_API const char *vphp_missing_extensions(size_t *out_len) {
    if (out_len) {
        *out_len = g_missing_len;
    }
    return g_missing;
}

/* Fill `g_missing` from the host's declared extensions and the live registry.
 *
 * Called exactly once, from the end of a successful `engine_start_locked`, while
 * `g_engine_lock` is held. Not exported: reading the registry is only safe while
 * the engine owns it, and the whole point of the snapshot is that callers never
 * touch the registry themselves. */
static void snapshot_missing_extensions(void) {
    size_t used = 0;
    g_missing[0] = '\0';

    const char *cursor = g_ini;
    while (*cursor) {
        const char *line_end = strchr(cursor, '\n');
        if (!line_end) {
            line_end = cursor + strlen(cursor);
        }
        size_t line_len = (size_t)(line_end - cursor);

        /* `extension = foo` with spaces is legal ini, so the key is matched after
         * trimming both sides rather than at column zero. */
        const char *key = cursor;
        const char *key_end = cursor + line_len;
        while (key < key_end && (*key == ' ' || *key == '\t')) {
            key++;
        }
        if ((size_t)(key_end - key) > strlen("extension=")) {
            const size_t key_len = strlen("extension");
            if (strncmp(key, "extension", key_len) == 0) {
                const char *name = key + key_len;
                while (name < key_end && (*name == ' ' || *name == '\t')) {
                    name++;
                }
                if (name < key_end && *name == '=') {
                    name++;
                    while (name < key_end && (*name == ' ' || *name == '\t')) {
                        name++;
                    }
                    const char *value_end = key_end;
                    while (value_end > name &&
                           (value_end[-1] == ' ' || value_end[-1] == '\t' || value_end[-1] == '\r')) {
                        value_end--;
                    }
                    /* Quoted values are legal and the quotes are not part of the name. */
                    if (value_end - name >= 2 && (*name == '"' || *name == '\'')
                        && value_end[-1] == *name) {
                        name++;
                        value_end--;
                    }
                    /* A bare file name, a path, and a `php_x.so`/`php_x.dll`
                     * spelling all mean the same module, so the comparison uses the
                     * module name PHP would register. */
                    for (const char *slash = value_end; slash > name; slash--) {
                        if (slash[-1] == '/' || slash[-1] == '\\') {
                            name = slash;
                            break;
                        }
                    }
                    const char *stem_end = value_end;
                    static const char *const suffixes[] = {".dll", ".so", ".dylib"};
                    for (size_t i = 0; i < sizeof(suffixes) / sizeof(suffixes[0]); i++) {
                        size_t suffix_len = strlen(suffixes[i]);
                        if ((size_t)(stem_end - name) > suffix_len) {
                            const char *tail = stem_end - suffix_len;
                            int same = 1;
                            for (size_t c = 0; c < suffix_len; c++) {
                                if (ascii_lower(tail[c]) != suffixes[i][c]) {
                                    same = 0;
                                    break;
                                }
                            }
                            if (same) {
                                stem_end = tail;
                                break;
                            }
                        }
                    }
                    if ((size_t)(stem_end - name) > 4
                        && ascii_lower(name[0]) == 'p' && ascii_lower(name[1]) == 'h'
                        && ascii_lower(name[2]) == 'p' && name[3] == '_') {
                        name += 4;
                    }

                    const size_t name_len = (size_t)(stem_end - name);
                    if (name_len > 0 && name_len < 128) {
                        char lower[128];
                        for (size_t c = 0; c < name_len; c++) {
                            lower[c] = ascii_lower(name[c]);
                        }
                        if (!zend_hash_str_exists(&module_registry, lower, name_len)) {
                            /* `sizeof` on the array, not on a pointer to it: this
                             * was briefly `sizeof(missing)` after `missing` became
                             * an alias for `g_missing`, which is 8, so every name
                             * was silently dropped and the check never fired. */
                            size_t room = sizeof(g_missing) > used + name_len + 2
                                              ? sizeof(g_missing) - used - 2
                                              : 0;
                            if (room >= name_len) {
                                if (used > 0) {
                                    g_missing[used++] = '\n';
                                }
                                memcpy(g_missing + used, lower, name_len);
                                used += name_len;
                                g_missing[used] = '\0';
                            }
                        }
                    }
                }
            }
        }
        cursor = line_end;
        if (*cursor == '\n') {
            cursor++;
        }
    }

    g_missing_len = used;
}

/* ============================================================ worker mode ============================================================ */

/*
 * One PHP request, many HTTP requests.
 *
 * The per-request path above re-enters PHP's request lifecycle for every HTTP
 * request: vphp_request_begin() -> script -> vphp_request_finish(), which is
 * php_request_startup() / php_request_shutdown() either side. That is honest,
 * and it is what vm_execute() does — but it means an application's bootstrap
 * (autoload, framework kernel, container) runs once per request, which for a
 * real PHP application is most of the request's cost.
 *
 * Worker mode inverts control. The ENTRYPOINT SCRIPT stays resident inside ONE
 * PHP request for the life of the lane and loops over requests itself:
 *
 *     while (($envelope = \Volucer\Worker\take_request()) !== null) {
 *         ... handle ...
 *         \Volucer\Worker\send_response($status, $headers, $body);
 *     }
 *
 * Everything above the loop runs once per lane instead of once per request. The
 * per-request cost is two native function calls plus whatever the application
 * does.
 *
 * # Why this is not merely "skip the request startup"
 *
 * php_request_shutdown() is what ends a request, and it is also what clears the
 * state a request leaves behind: the SAPI output and headers, the object store,
 * shutdown functions, output buffers, the INI modifications, the error
 * high-water mark. A resident request gets none of that. So the reset shutdown
 * would have done has to be done here, per iteration — and the part that CANNOT
 * be reset (the user symbol table, class and function tables, constants,
 * included files) is exactly the part a worker keeps on purpose. That is what
 * makes the application's booted state persist.
 *
 * # Why the entrypoint runs under its own guard
 *
 * The script is long-lived, so exit() ends the LANE, not a request. A bailout
 * inside it (memory_limit, a timeout, an extension bailing) leaves the executor
 * in a state that cannot be repaired without the shutdown this mode does not
 * perform, so it ends the lane too and the host replaces the thread. Both are
 * reported to the host as what they are rather than swallowed.
 */

/* The host's side of the exchange for THIS lane. A thread-local because a lane is
 * a thread and its ops belong to it; NULL on any thread that is not running a
 * worker, which is what makes the native functions safe to call from an ordinary
 * per-request script — they answer null instead of crashing. */
ZEND_TLS const vphp_worker_ops *g_worker_ops;

/* Set while an entrypoint script is resident on this thread. */
ZEND_TLS int g_worker_active;

/* 1 while a request is in flight: take_request() returned a request whose
 * send_response has not been called yet. Answers both "did the loop ever start"
 * and "was a request left unanswered", and refuses a second take_request before
 * the previous one was answered — which would otherwise drop a response
 * silently. */
ZEND_TLS int g_worker_in_flight;

/* The timeout each request in this lane gets, in seconds. 0 disarms, matching
 * PHP's own max_execution_time=0. Set by vphp_worker_run(). */
ZEND_TLS zend_long g_worker_timeout_seconds;

/* The request the script is currently holding. Owned by the host and borrowed
 * for the iteration — see the ABI's lifetime rule. Kept in a thread-local so
 * send_response() and the envelope accessors can reach it. */
ZEND_TLS vphp_worker_request g_worker_request;

/* 1 once a streamed request's body has been read to the end (or failed). */
ZEND_TLS int g_worker_body_done;

/* 1 while a streamed response opened by stream_begin() is waiting for
 * stream_end(). send_response() and take_request() are refused meanwhile. */
ZEND_TLS int g_worker_stream_open;

/* Backs vphp_read_post() for a streamed worker request: the resident request
 * already exists, but php://input inside the script reads through the SAPI's
 * read_post callback, so it must pull from the host as well. */
ZEND_TLS vphp_body_source g_worker_body_source;

static long vphp_worker_body_read(char *buffer, size_t count, void *context) {
    (void)context;
    if (!g_worker_ops || !g_worker_ops->read_body) {
        return -1;
    }
    const char *data = NULL;
    size_t len = 0;
    int rc = g_worker_ops->read_body(&data, &len, count, g_worker_ops->context);
    if (rc == 1) {
        size_t take = len < count ? len : count;
        if (data && take > 0) {
            memcpy(buffer, data, take);
        }
        return (long)take;
    }
    return rc == 0 ? 0 : (long)rc;
}

/* Incremented on every take_request() that returns a request. */
ZEND_TLS zend_long g_worker_generation;

/* \Volucer\Worker\Envelope, registered by the worker module's MINIT. */
static zend_class_entry *vphp_envelope_ce = NULL;

/* \Volucer\Worker\BodyException, registered by the worker module's MINIT. */
static zend_class_entry *vphp_body_exception_ce = NULL;

static void volucer_throw_body_exception(int code) {
    int status = code == -2 ? 413 : code == -3 ? 408 : 502;
    const char *message = code == -2
                              ? "the request body exceeds the server's max_body limit"
                              : code == -3 ? "timed out reading the request body"
                                           : "reading the request body failed";
    zend_throw_exception(vphp_body_exception_ce, message, status);
}

/* The private property carrying an envelope's generation. */
#define VPHP_ENVELOPE_PROP "_volucerGeneration"

/* --------------------------------------------------- the envelope class */

/*
 * \Volucer\Worker\Envelope is a real class rather than a stdClass, so an adapter
 * can type-hint it and a typo is an error rather than a null property. Its data
 * is NOT copied into properties: every accessor reads the thread-locals above,
 * which are valid until this iteration's send_response. Copying would put an
 * allocation per field per request on the hot path to avoid a lifetime rule the
 * host already has to follow.
 *
 * The generation stamp is what makes a STASHED envelope detectable. A script that
 * parks its envelope in a global and reads it during a later request would
 * otherwise be handed the next request's data. It gets an empty answer instead:
 * wrong-but-safe rather than wrong-and-leaking.
 *
 * Deliberately absent: parsed query/posto bodies. Those are an adapter concern —
 * parse_str() and the framework's own body parsing do them better than a
 * reimplementation here would, and `body()` plus `queryString()` hand over the
 * exact bytes they need.
 */

/* The live-envelope test every accessor performs. */
static int envelope_is_current(zval *object) {
    zval *gen;
    if (!object || Z_TYPE_P(object) != IS_OBJECT
        || !instanceof_function(Z_OBJCE_P(object), vphp_envelope_ce)) {
        return 0;
    }
    gen = zend_read_property(vphp_envelope_ce, Z_OBJ_P(object),
                             ZEND_STRL(VPHP_ENVELOPE_PROP), 0, NULL);
    return gen && Z_TYPE_P(gen) == IS_LONG && Z_LVAL_P(gen) == g_worker_generation;
}

/* Build one PHP array from an array of pairs.
 *
 * An empty source yields an empty array rather than NULL: every accessor is
 * documented to return an array, so an adapter writing
 * `$request->headers()['Host'] ?? null` does not have to null-check the array.
 * The strings are copied, which is what makes the array safe to keep past the
 * iteration even though the request itself is not. */
static void build_pairs_array(zval *out, const vphp_pair *pairs, size_t count) {
    array_init_size(out, (uint32_t)count);
    if (!pairs) {
        return;
    }
    for (size_t i = 0; i < count; i++) {
        if (!pairs[i].name || pairs[i].name_len == 0) {
            continue;
        }
        add_assoc_stringl_ex(out, pairs[i].name, pairs[i].name_len,
                             (char *)(pairs[i].value ? pairs[i].value : ""),
                             pairs[i].value ? pairs[i].value_len : 0);
    }
}

static PHP_METHOD(Volucer_Worker_Envelope, serverVars) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis())) {
        array_init(return_value);
        return;
    }
    build_pairs_array(return_value, g_worker_request.server, g_worker_request.server_count);
}

static PHP_METHOD(Volucer_Worker_Envelope, headers) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis())) {
        array_init(return_value);
        return;
    }
    build_pairs_array(return_value, g_worker_request.headers, g_worker_request.header_count);
}

/* The HTTP method. */
static PHP_METHOD(Volucer_Worker_Envelope, method) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis())) {
        RETURN_EMPTY_STRING();
    }
    RETURN_STRINGL(g_worker_request.method ? g_worker_request.method : "",
                   g_worker_request.method_len);
}

/* The path, without a query string — what a router matches on. */
static PHP_METHOD(Volucer_Worker_Envelope, path) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis())) {
        RETURN_EMPTY_STRING();
    }
    RETURN_STRINGL(g_worker_request.path ? g_worker_request.path : "",
                   g_worker_request.path_len);
}

/* The whole request target, path and query — what a framework logs, and what
 * REQUEST_URI carries in per-request mode. */
static PHP_METHOD(Volucer_Worker_Envelope, uri) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis())) {
        RETURN_EMPTY_STRING();
    }
    RETURN_STRINGL(g_worker_request.uri ? g_worker_request.uri : "",
                   g_worker_request.uri_len);
}

/* The raw query string, without the leading '?'. */
static PHP_METHOD(Volucer_Worker_Envelope, queryString) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis())) {
        RETURN_EMPTY_STRING();
    }
    RETURN_STRINGL(g_worker_request.query ? g_worker_request.query : "",
                   g_worker_request.query_len);
}

/* ?string. The null-versus-empty distinction is preserved all the way from the
 * host, because PHP's own body parsing treats the two differently. */
static PHP_METHOD(Volucer_Worker_Envelope, contentType) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis()) || !g_worker_request.content_type) {
        RETURN_NULL();
    }
    RETURN_STRINGL(g_worker_request.content_type, g_worker_request.content_type_len);
}

static PHP_METHOD(Volucer_Worker_Envelope, cookieHeader) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis()) || !g_worker_request.cookie) {
        RETURN_NULL();
    }
    RETURN_STRINGL(g_worker_request.cookie, g_worker_request.cookie_len);
}

/* Whether the request body is pulled in chunks (readBody()) rather than
 * already in memory. */
static PHP_METHOD(Volucer_Worker_Envelope, bodyStreamed) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis())) {
        RETURN_FALSE;
    }
    RETURN_BOOL(g_worker_request.body_streamed != 0);
}

/* Read the next chunk of a streamed request body, at most $maxBytes long.
 * Returns false at the end; throws BodyException (code 413/408/502) when the
 * body failed. On a buffered request the whole body is returned once. */
static PHP_METHOD(Volucer_Worker_Envelope, readBody) {
    zend_long max_bytes = 65536;
    ZEND_PARSE_PARAMETERS_START(0, 1)
        Z_PARAM_OPTIONAL
        Z_PARAM_LONG(max_bytes)
    ZEND_PARSE_PARAMETERS_END();

    if (max_bytes < 1) {
        zend_value_error("readBody(): Argument #1 ($maxBytes) must be greater than 0");
        return;
    }
    if (!envelope_is_current(getThis()) || g_worker_body_done) {
        RETURN_FALSE;
    }
    if (!g_worker_request.body_streamed) {
        g_worker_body_done = 1;
        RETURN_STRINGL(g_worker_request.body ? g_worker_request.body : "",
                       g_worker_request.body_len);
    }
    if (!g_worker_active || !g_worker_ops || !g_worker_ops->read_body) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\Envelope::readBody() is not supported by this host");
        return;
    }
    const char *data = NULL;
    size_t len = 0;
    int rc;
    zend_try {
        rc = g_worker_ops->read_body(&data, &len, (size_t)max_bytes, g_worker_ops->context);
    } zend_catch {
        rc = -1;
    } zend_end_try();
    if (rc == 1) {
        RETURN_STRINGL(data ? data : "", data ? len : 0);
    }
    g_worker_body_done = 1;
    if (rc == 0) {
        RETURN_FALSE;
    }
    volucer_throw_body_exception(rc);
}

/* The raw request body: the same bytes php://input would read in per-request
 * mode, and the same bytes an adapter hands a PSR-7 stream. On a streamed
 * request this drains what readBody() has not consumed yet into one string. */
static PHP_METHOD(Volucer_Worker_Envelope, body) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis())) {
        RETURN_EMPTY_STRING();
    }
    if (!g_worker_request.body_streamed) {
        RETURN_STRINGL(g_worker_request.body ? g_worker_request.body : "",
                       g_worker_request.body_len);
    }
    if (g_worker_body_done || !g_worker_active || !g_worker_ops || !g_worker_ops->read_body) {
        RETURN_EMPTY_STRING();
    }
    smart_str buf = {0};
    for (;;) {
        const char *data = NULL;
        size_t len = 0;
        int rc;
        zend_try {
            rc = g_worker_ops->read_body(&data, &len, 65536, g_worker_ops->context);
        } zend_catch {
            rc = -1;
        }
        zend_end_try();
        if (rc == 1) {
            if (data && len > 0) {
                smart_str_appendl(&buf, data, len);
            }
            continue;
        }
        g_worker_body_done = 1;
        if (rc == 0) {
            break;
        }
        smart_str_free(&buf);
        volucer_throw_body_exception(rc);
        return;
    }
    if (!buf.s) {
        RETURN_EMPTY_STRING();
    }
    smart_str_0(&buf);
    RETURN_STR(buf.s);
}

/* The structured WebSocket event this request reports, or null for an ordinary
 * request: ['event' => 'open'|'message'|'close', 'connection' => int, 'binary' => bool]. */
static PHP_METHOD(Volucer_Worker_Envelope, websocket) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (!envelope_is_current(getThis()) || g_worker_request.ws_kind == 0) {
        RETURN_NULL();
    }
    const char *event = NULL;
    switch (g_worker_request.ws_kind) {
        case 1: event = "open"; break;
        case 2: event = "message"; break;
        case 3: event = "close"; break;
        default: RETURN_NULL();
    }
    array_init(return_value);
    add_assoc_string(return_value, "event", event);
    add_assoc_long(return_value, "connection", (zend_long)g_worker_request.ws_connection);
    add_assoc_bool(return_value, "binary", g_worker_request.ws_binary != 0);
}

ZEND_BEGIN_ARG_INFO_EX(arginfo_volucer_envelope_noargs, 0, 0, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_volucer_envelope_readBody, 0, 0, 0)
    ZEND_ARG_INFO(0, maxBytes)
ZEND_END_ARG_INFO()

static const zend_function_entry vphp_envelope_methods[] = {
    PHP_ME(Volucer_Worker_Envelope, serverVars,   arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, headers,      arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, method,       arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, path,         arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, uri,          arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, queryString,  arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, contentType,  arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, cookieHeader, arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, body,         arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, bodyStreamed, arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, readBody,     arginfo_volucer_envelope_readBody, ZEND_ACC_PUBLIC)
    PHP_ME(Volucer_Worker_Envelope, websocket,    arginfo_volucer_envelope_noargs, ZEND_ACC_PUBLIC)
    PHP_FE_END
};

/* --------------------------------------------------- the native functions */

/*
 * The per-iteration reset: everything php_request_shutdown() would have cleared
 * that a new request must not inherit.
 *
 * Every field mirrors what vphp_request_begin() resets after
 * php_request_startup(), which is the safety argument — the two paths reset the
 * same set. What is deliberately absent is the lifecycle itself: the user symbol
 * table, class and function tables and included-files list survive, because that
 * is the application the mode exists to keep booted.
 */
static void worker_reset_iteration(void) {
    /* Capture buffers: the previous response's body, headers and log. */
    g_output_len = 0;
    g_headers_len = 0;
    g_span_count = 0;
    g_log_len = 0;
    g_fatal_seen = 0;
    g_status = 200;
    g_body_pos = 0;
    g_exit_unwound = 0;

    /* Drop the headers the previous response emitted. In per-request mode
     * php_request_shutdown() does this; a resident request never runs it, so
     * without this every response accumulates every earlier response's headers —
     * a second Set-Cookie after the first cookie, a stale Cache-Control after the
     * first one was set. */
    zend_llist_clean(&SG(sapi_headers).headers);
    if (SG(sapi_headers).mimetype) {
        efree(SG(sapi_headers).mimetype);
        SG(sapi_headers).mimetype = NULL;
    }

    /* The same three the per-request path resets after startup, for the same
     * reason: a prior request's explicit status or sent-headers flag otherwise
     * leaks in, so a handler returning 200 reports the previous request's 201 or
     * a previous fatal's 500. */
    SG(sapi_headers).http_response_code = 200;
    SG(headers_sent) = 0;
    SG(request_info).no_headers = 0;

    /* PG(last_error_type) is a high-water mark that request startup would have
     * cleared. Without this, one fatal early in the lane's life makes every later
     * response report had_fatal. */
    PG(last_error_type) = 0;

    /* The request pointers, cleared so the gap between iterations cannot read the
     * previous request's bytes. */
    memset(&g_worker_request, 0, sizeof(g_worker_request));
    g_body = NULL;
    g_body_len = 0;
    g_body_pos = 0;
    g_body_source = NULL;
    g_body_error = 0;
    g_cookie = NULL;
    g_worker_body_done = 0;
    g_worker_stream_open = 0;

    /* Userland output buffers. A script that called ob_start() and never closed
     * it would otherwise nest one buffer deeper on every request until the
     * process died — the classic worker-mode leak. Ending them flushes whatever
     * the previous request left into the capture buffer the lines above have
     * already discarded.
     *
     * Under a guard, because an ob handler is userland code that may throw. */
    zend_try {
        php_output_end_all();
    } zend_catch {
        /* A throwing handler forfeits its buffer; the reset continues. */
    } zend_end_try();

    /* An exception pending at the iteration boundary belongs to the last handler,
     * not this one. */
    if (EG(exception)) {
        zend_clear_exception();
    }

    /* The deadline must not be armed while this thread is idle: an
     * unbounded wait in take_request would trip it and kill a healthy lane.
     * take_request re-arms it per request. */
    vphp_arm_deadline(0);
    EG(timeout_seconds) = 0;

    g_worker_in_flight = 0;
}

/*
 * \Volucer\Worker\take_request(): ?\Volucer\Worker\Envelope
 *
 * Runs the per-iteration reset, blocks in the host for the next request, and
 * returns an Envelope — or null when the host said the lane should end.
 *
 * The reset happens BEFORE the block, so the finished response's headers and
 * output are already released while this thread is idle. That ordering is what
 * makes an idle lane hold no memory belonging to a completed request.
 */
static PHP_FUNCTION(volucer_worker_take_request) {
    ZEND_PARSE_PARAMETERS_NONE();

    if (!g_worker_active || !g_worker_ops || !g_worker_ops->take_request) {
        /* Called outside a worker: an ordinary per-request script that imported
         * the SDK. Null is the correct answer — it ends a `while (... !== null)`
         * loop immediately rather than hanging. */
        RETURN_NULL();
    }

    if (g_worker_in_flight) {
        /* The script asked for a second request without answering the first. That
         * response would be lost silently, so this is a hard error: an adapter bug
         * that only appears under load is worse than one that appears on the
         * first request. */
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\take_request() was called again before "
                         "\\Volucer\\Worker\\send_response() answered the previous request");
        RETURN_NULL();
    }

    worker_reset_iteration();

    vphp_worker_request req;
    memset(&req, 0, sizeof(req));
    int have = g_worker_ops->take_request(&req, g_worker_ops->context);

    if (have != 1) {
        if (have < 0) {
            /* The host failed rather than finished. Recorded so a diagnostic can
             * say so; the script still sees null, because there is no request to
             * hand it. */
            set_last_error("the host's take_request callback failed");
        }
        /* 0 is a graceful end: drain, recycle, or shutdown. Either way the
         * script's loop ends, which is what null means. */
        RETURN_NULL();
    }

    /* The envelope accessors read these thread-locals, so the request is
     * published before the object that reads it exists. */
    g_worker_request = req;
    g_worker_generation++;
    g_worker_in_flight = 1;

    /* The state php://input, $_POST parsing and any framework reading request
     * info directly will consult. Assigned from the host's borrowed pointers,
     * which is why the ABI requires them to outlive this iteration. */
    g_body = req.body_streamed ? NULL : req.body;
    g_body_len = req.body_streamed ? 0 : req.body_len;
    g_body_pos = 0;
    g_body_source = req.body_streamed ? &g_worker_body_source : NULL;
    g_body_error = 0;
    g_cookie = req.cookie;

    SG(request_info).request_method = (char *)req.method;
    SG(request_info).request_uri = (char *)req.uri;
    SG(request_info).query_string = (char *)req.query;
    SG(request_info).content_type = req.content_type;
    SG(request_info).cookie_data = (char *)req.cookie;
    SG(request_info).content_length = (zend_long)(req.body_streamed ? 0 : req.body_len);

    /* A fresh response is being produced, so the SAPI must not believe headers
     * already went out. php_request_startup() would have arranged this; the reset
     * above and these two lines are its replacement on this path. */
    SG(sapi_headers).http_response_code = 200;
    SG(headers_sent) = 0;

    /* Arm this thread's deadline for THIS request only. A request with no deadline
     * leaves it disarmed, matching max_execution_time=0. On the monitor build this records
     * a deadline for the monitor rather than arming PHP's timer; on the per-thread-timer and
     * NTS builds it arms PHP's own timer and mirrors the value into the INI entry. Passing 0
     * (no deadline) disarms whatever a previous request left armed. */
    vphp_arm_deadline(g_worker_timeout_seconds);

    object_init_ex(return_value, vphp_envelope_ce);
    zend_update_property_long(vphp_envelope_ce, Z_OBJ_P(return_value),
                              ZEND_STRL(VPHP_ENVELOPE_PROP), g_worker_generation);
}

/* Build the ordered header pair list from a PHP header array. Two shapes are
 * accepted: a map `name => string|list<string>` (one header per list element)
 * and the SDK's canonical pair list `[[name, value], ...]`, which preserves
 * order and repeated names. */
static uint32_t vphp_build_header_pairs(zval *headers, vphp_pair **out_pairs,
                                        zend_string ***out_owned) {
    uint32_t allocated = zend_hash_num_elements(Z_ARRVAL_P(headers));
    uint32_t built = 0;
    vphp_pair *pairs = NULL;
    zend_string **owned = NULL;

    if (allocated > 0) {
        pairs = safe_emalloc(allocated, sizeof(*pairs), 0);
        owned = safe_emalloc((size_t)allocated * 2, sizeof(*owned), 0);

        zend_ulong index;
        zend_string *key;
        zval *val;
        ZEND_HASH_FOREACH_KEY_VAL(Z_ARRVAL_P(headers), index, key, val) {
            if (key && ZSTR_LEN(key) > 0) {
                if (Z_TYPE_P(val) == IS_ARRAY) {
                    uint32_t extra = zend_hash_num_elements(Z_ARRVAL_P(val));
                    uint32_t total = built + extra;
                    if (total > allocated) {
                        allocated = total;
                        pairs = safe_erealloc(pairs, allocated, sizeof(*pairs), 0);
                        owned = safe_erealloc(owned, (size_t)allocated * 2, sizeof(*owned), 0);
                    }

                    zval *item;
                    ZEND_HASH_FOREACH_VAL(Z_ARRVAL_P(val), item) {
                        if (built >= total) {
                            break;
                        }
                        zend_string *value = zval_get_string(item);
                        pairs[built].name      = ZSTR_VAL(key);
                        pairs[built].name_len  = ZSTR_LEN(key);
                        pairs[built].value     = ZSTR_VAL(value);
                        pairs[built].value_len = ZSTR_LEN(value);
                        owned[built * 2]       = NULL;
                        owned[built * 2 + 1]   = value;
                        built++;
                    } ZEND_HASH_FOREACH_END();
                    continue;
                }
                if (built >= allocated) {
                    allocated = built + 1;
                    pairs = safe_erealloc(pairs, allocated, sizeof(*pairs), 0);
                    owned = safe_erealloc(owned, (size_t)allocated * 2, sizeof(*owned), 0);
                }
                zend_string *value = zval_get_string(val);
                pairs[built].name      = ZSTR_VAL(key);
                pairs[built].name_len  = ZSTR_LEN(key);
                pairs[built].value     = ZSTR_VAL(value);
                pairs[built].value_len = ZSTR_LEN(value);
                owned[built * 2]       = NULL;
                owned[built * 2 + 1]   = value;
                built++;
                continue;
            }

            /* A [name, value] pair: `[[name, value], ...]` is numeric-keyed. */
            if (Z_TYPE_P(val) == IS_ARRAY) {
                zval *name_zv = zend_hash_index_find(Z_ARRVAL_P(val), 0);
                zval *value_zv = zend_hash_index_find(Z_ARRVAL_P(val), 1);
                if (!name_zv || !value_zv) {
                    continue;
                }
                zend_string *name = zval_get_string(name_zv);
                if (ZSTR_LEN(name) == 0) {
                    zend_string_release(name);
                    continue;
                }
                if (built >= allocated) {
                    allocated = built + 1;
                    pairs = safe_erealloc(pairs, allocated, sizeof(*pairs), 0);
                    owned = safe_erealloc(owned, (size_t)allocated * 2, sizeof(*owned), 0);
                }
                zend_string *value = zval_get_string(value_zv);
                pairs[built].name      = ZSTR_VAL(name);
                pairs[built].name_len  = ZSTR_LEN(name);
                pairs[built].value     = ZSTR_VAL(value);
                pairs[built].value_len = ZSTR_LEN(value);
                owned[built * 2]       = name;
                owned[built * 2 + 1]   = value;
                built++;
            }
        } ZEND_HASH_FOREACH_END();
    }

    *out_pairs = pairs;
    *out_owned = owned;
    return built;
}

static void vphp_free_header_pairs(vphp_pair *pairs, zend_string **owned, uint32_t built) {
    for (uint32_t i = 0; i < built * 2; i++) {
        if (owned[i]) {
            zend_string_release(owned[i]);
        }
    }
    if (owned) { efree(owned); }
    if (pairs) { efree(pairs); }
}

/*
 * \Volucer\Worker\send_response(int $status, array $headers, string $body): void
 *
 * Hands one response to the host.
 */
static PHP_FUNCTION(volucer_worker_send_response) {
    zend_long status = 200;
    zval *headers = NULL;
    zend_string *body = NULL;

    ZEND_PARSE_PARAMETERS_START(3, 3)
        Z_PARAM_LONG(status)
        Z_PARAM_ARRAY(headers)
        Z_PARAM_STR(body)
    ZEND_PARSE_PARAMETERS_END();

    if (!g_worker_active || !g_worker_ops || !g_worker_ops->send_response) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\send_response() was called outside a worker lane");
        return;
    }
    if (!g_worker_in_flight) {
        /* Answering a request that was never handed out — a stale envelope, or two
         * sends for one take. The host has no request to match this against, so
         * delivering it would answer the NEXT one. */
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\send_response() was called with no request in flight");
        return;
    }
    if (g_worker_stream_open) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\send_response() was called while a streamed response is open; call stream_end() first");
        return;
    }

    vphp_pair *pairs = NULL;
    zend_string **owned = NULL;
    uint32_t built = vphp_build_header_pairs(headers, &pairs, &owned);

    vphp_worker_response response;
    memset(&response, 0, sizeof(response));
    response.status       = (int)status;
    response.headers      = pairs;
    response.header_count = built;
    response.body         = ZSTR_VAL(body);
    response.body_len     = ZSTR_LEN(body);

    /* The request is answered whatever the host does with it. Cleared before the
     * call so a throwing host cannot leave take_request refusing for ever. */
    g_worker_in_flight = 0;

    /* The callback may not unwind and may not call back in, so a bailout escaping
     * it is a host bug — but guarding is still right, because unguarded it would
     * reach the entrypoint's own guard and be reported as the SCRIPT bailing,
     * which is the diagnostic that sends someone to the wrong component. */
    zend_try {
        g_worker_ops->send_response(&response, g_worker_ops->context);
    } zend_catch {
        /* Nothing to undo: the response is delivered either way. */
    } zend_end_try();

    vphp_free_header_pairs(pairs, owned, built);
}

/*
 * \Volucer\Worker\stream_begin(int $status, array $headers): bool
 *
 * Open a streamed response. Returns true when the host relays the chunks as
 * they arrive, false when the host will buffer the whole body (relay policy
 * refused) — stream_write()/stream_end() are still used the same way.
 */
static PHP_FUNCTION(volucer_worker_stream_begin) {
    zend_long status = 200;
    zval *headers = NULL;

    ZEND_PARSE_PARAMETERS_START(2, 2)
        Z_PARAM_LONG(status)
        Z_PARAM_ARRAY(headers)
    ZEND_PARSE_PARAMETERS_END();

    if (!g_worker_active || !g_worker_ops || !g_worker_ops->open_response
        || !g_worker_ops->write_response_chunk || !g_worker_ops->end_response) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\stream_begin() is not supported outside a worker lane");
        return;
    }
    if (!g_worker_in_flight) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\stream_begin() was called with no request in flight");
        return;
    }
    if (g_worker_stream_open) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\stream_begin() was called while a streamed response is already open");
        return;
    }

    vphp_pair *pairs = NULL;
    zend_string **owned = NULL;
    uint32_t built = vphp_build_header_pairs(headers, &pairs, &owned);

    int rc;
    /* Guarded: the callback may not unwind, and a host that throws must not
     * be mistaken for the script bailing. */
    zend_try {
        rc = g_worker_ops->open_response((int)status, pairs, built, g_worker_ops->context);
    } zend_catch {
        rc = -1;
    }
    zend_end_try();

    vphp_free_header_pairs(pairs, owned, built);

    if (rc < 0) {
        zend_throw_exception(spl_ce_RuntimeException,
                             "the host refused to start the streamed response", 0);
        return;
    }
    g_worker_stream_open = 1;
    RETURN_BOOL(rc == 1);
}

/*
 * \Volucer\Worker\stream_write(string $chunk): bool
 *
 * Write one chunk to the open streamed response. Returns false when the client
 * is gone and the caller should stop producing.
 */
static PHP_FUNCTION(volucer_worker_stream_write) {
    zend_string *chunk = NULL;

    ZEND_PARSE_PARAMETERS_START(1, 1)
        Z_PARAM_STR(chunk)
    ZEND_PARSE_PARAMETERS_END();

    if (!g_worker_active || !g_worker_ops || !g_worker_ops->write_response_chunk) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\stream_write() is not supported outside a worker lane");
        return;
    }
    if (!g_worker_stream_open) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\stream_write() was called with no streamed response open");
        return;
    }

    int rc;
    zend_try {
        rc = g_worker_ops->write_response_chunk(ZSTR_VAL(chunk), ZSTR_LEN(chunk),
                                                g_worker_ops->context);
    } zend_catch {
        rc = -1;
    }
    zend_end_try();

    if (rc < 0) {
        zend_throw_exception(spl_ce_RuntimeException,
                             "writing a chunk of the streamed response failed", 0);
        return;
    }
    RETURN_BOOL(rc == 1);
}

/*
 * \Volucer\Worker\stream_end(bool $complete = true): void
 *
 * Finish the streamed response. complete = false marks it truncated, which
 * closes the client connection without a clean end.
 */
static PHP_FUNCTION(volucer_worker_stream_end) {
    bool complete = 1;

    ZEND_PARSE_PARAMETERS_START(0, 1)
        Z_PARAM_OPTIONAL
        Z_PARAM_BOOL(complete)
    ZEND_PARSE_PARAMETERS_END();

    if (!g_worker_active || !g_worker_ops || !g_worker_ops->end_response) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\stream_end() is not supported outside a worker lane");
        return;
    }
    if (!g_worker_stream_open) {
        zend_throw_error(NULL,
                         "\\Volucer\\Worker\\stream_end() was called with no streamed response open");
        return;
    }

    g_worker_stream_open = 0;
    g_worker_in_flight = 0;

    zend_try {
        g_worker_ops->end_response(complete ? 1 : 0, g_worker_ops->context);
    } zend_catch {
        /* Nothing to undo: the response is finished either way. */
    }
    zend_end_try();
}

ZEND_BEGIN_ARG_INFO_EX(arginfo_volucer_worker_take_request, 0, 0, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_volucer_worker_send_response, 0, 0, 3)
    ZEND_ARG_INFO(0, status)
    ZEND_ARG_INFO(0, headers)
    ZEND_ARG_INFO(0, body)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_volucer_worker_stream_begin, 0, 0, 2)
    ZEND_ARG_INFO(0, status)
    ZEND_ARG_INFO(0, headers)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_volucer_worker_stream_write, 0, 0, 1)
    ZEND_ARG_INFO(0, chunk)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_INFO_EX(arginfo_volucer_worker_stream_end, 0, 0, 0)
    ZEND_ARG_INFO(0, complete)
ZEND_END_ARG_INFO()

/* The free functions. The fully-qualified name is required: a namespaced function
 * is stored lowercased with a backslash separator, so
 * `\Volucer\Worker\take_request()` resolves only against an entry named exactly
 * this way. */
static const zend_function_entry vphp_worker_functions[] = {
    ZEND_NS_NAMED_FE("Volucer\\Worker", take_request,
                     ZEND_FN(volucer_worker_take_request),
                     arginfo_volucer_worker_take_request)
    ZEND_NS_NAMED_FE("Volucer\\Worker", send_response,
                     ZEND_FN(volucer_worker_send_response),
                     arginfo_volucer_worker_send_response)
    ZEND_NS_NAMED_FE("Volucer\\Worker", stream_begin,
                     ZEND_FN(volucer_worker_stream_begin),
                     arginfo_volucer_worker_stream_begin)
    ZEND_NS_NAMED_FE("Volucer\\Worker", stream_write,
                     ZEND_FN(volucer_worker_stream_write),
                     arginfo_volucer_worker_stream_write)
    ZEND_NS_NAMED_FE("Volucer\\Worker", stream_end,
                     ZEND_FN(volucer_worker_stream_end),
                     arginfo_volucer_worker_stream_end)
    PHP_FE_END
};

/* --------------------------------------------------- module registration */

/*
 * MINIT for the worker surface.
 *
 * The class must be registered HERE rather than from the bare embed startup shim:
 * zend_register_internal_class() reads EG(current_module) while registering the
 * method table, and EG(current_module) is non-NULL only inside a real module's
 * MINIT. Registering the class where EG(current_module) is NULL does not fail —
 * it crashes.
 *
 * Registering it from MINIT also puts the functions in CG(function_table) during
 * module startup, which is the table zend_startup() freezes into
 * GLOBAL_FUNCTION_TABLE — the one every TSRM thread copies when it attaches. A
 * registration made after startup lands in a table no lane thread ever reads.
 */
static PHP_MINIT_FUNCTION(volucer_worker) {
    zend_class_entry ce;
    INIT_NS_CLASS_ENTRY(ce, "Volucer\\Worker", "Envelope", vphp_envelope_methods);
    vphp_envelope_ce = zend_register_internal_class(&ce);
    if (!vphp_envelope_ce) {
        return FAILURE;
    }
    vphp_envelope_ce->ce_flags |= ZEND_ACC_FINAL;

    /* Declared NULL and private: an adapter must not see the stamp, and a script
     * that could write it could defeat the stale-envelope check. A NULL default is
     * deliberately the only kind — an internal class's default property table
     * cannot hold a refcounted value. */
    zend_declare_property_null(vphp_envelope_ce, ZEND_STRL(VPHP_ENVELOPE_PROP),
                               ZEND_ACC_PRIVATE);

    INIT_NS_CLASS_ENTRY(ce, "Volucer\\Worker", "BodyException", NULL);
    vphp_body_exception_ce = zend_register_internal_class_ex(&ce, spl_ce_RuntimeException);
    if (!vphp_body_exception_ce) {
        return FAILURE;
    }

    return SUCCESS;
}

/* The module whose MINIT and function table carry the worker surface. Passed to
 * php_module_startup() as its `additional_module`, which is what gives MINIT the
 * module context it needs and puts the functions where lanes will find them. */
static zend_module_entry vphp_worker_module_entry = {
    STANDARD_MODULE_HEADER,
    "volucer_worker",            /* name */
    vphp_worker_functions,       /* functions: the namespaced free functions */
    PHP_MINIT(volucer_worker),   /* MINIT: registers the Envelope class */
    NULL,                        /* MSHUTDOWN */
    NULL,                        /* RINIT */
    NULL,                        /* RSHUTDOWN */
    NULL,                        /* MINFO */
    "1.0",                       /* version */
    STANDARD_MODULE_PROPERTIES
};

/* --------------------------------------------------- the resident request */

/*
 * Run the entrypoint once, under a guard, and classify how it ended.
 *
 * The same SETJMP/classification shape as run_script() above, for the same reason:
 * the difference between "the loop ended" and "a bailout killed it" is only
 * visible here, and the two mean opposite things to the host.
 */
static int run_worker_script(const char *entrypoint) {
    int result = VPHP_OK;

    JMP_BUF *outer = EG(bailout);
    JMP_BUF frame;
    EG(bailout) = &frame;

    int state = BAILOUT_NONE;
    int saved = bailout_span_begin(state);

    if (SETJMP(frame) == 0) {
        zend_file_handle primary;
        zend_stream_init_filename(&primary, entrypoint);

        zend_try {
            PG(during_request_startup) = 0;
            zend_op_array *op_array = zend_compile_file(&primary, ZEND_REQUIRE);
            if (primary.opened_path) {
                zend_hash_add_empty_element(&EG(included_files), primary.opened_path);
            }
            if (!op_array) {
                if (EG(exception)) {
                    zend_try {
                        zend_exception_error(EG(exception), E_ERROR);
                    } zend_end_try();
                }
                result = VPHP_BAILOUT;
            } else {
                zend_execute(op_array, NULL);
#if PHP_VERSION_ID < 80600
                zend_exception_restore();
#endif
                if (UNEXPECTED(EG(exception))) {
                    if (zend_is_unwind_exit(EG(exception))) {
                        /* The script exited. In worker mode that ends the LANE, not
                         * a request: a framework calling exit() has asked to stop
                         * serving. Between requests that is a clean stop;
                         * mid-request it is a lost answer, which the host reports
                         * as a 500 for the request still in flight. */
                        zend_clear_exception();
                        result = g_worker_in_flight ? VPHP_EXIT : VPHP_OK;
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
                        result = VPHP_OK;
                    }
                }
                zend_destroy_static_vars(op_array);
                destroy_op_array(op_array);
                efree_size(op_array, sizeof(zend_op_array));
            }
        } zend_catch {
            result = VPHP_BAILOUT;
        } zend_end_try();

        zend_destroy_file_handle(&primary);
    } else {
        /* A bailout raised outside the script's own guard. */
        result = VPHP_BAILOUT;
    }

    EG(bailout) = outer;
    state = bailout_span_end(state, saved);

#ifdef VPHP_HAS_DELAYED_OOM
    /* While this state is HANDLED, zend_call_function() refuses every callback, so
     * the shutdown this function's caller runs would silently skip every shutdown
     * function and output handler. */
    if (EG(delayed_oom).state == ZEND_OOM_STATE_HANDLED) {
        EG(delayed_oom).state = ZEND_OOM_STATE_NONE;
    }
#endif

    if (state == BAILOUT_GENUINE) {
        /* The resident request cannot be repaired without the shutdown this mode
         * will not perform, so the lane is finished and the host replaces the
         * thread. A timeout is told apart because it is the one bailout that is
         * not a defect. */
        if (PG(last_error_message)
            && strncmp(ZSTR_VAL(PG(last_error_message)),
                       "Maximum execution time of", 25) == 0) {
            return VPHP_TIMEOUT;
        }
        return VPHP_BAILOUT;
    }

    /* A fatal recorded while the script ran — an uncaught Throwable, an OOM
     * reported with E_DONT_BAIL — is still a fatal even though the engine returned
     * normally. Same mask as the per-request path. */
    const int fatal_mask = E_ERROR | E_CORE_ERROR | E_COMPILE_ERROR
                           | E_USER_ERROR | E_RECOVERABLE_ERROR | E_PARSE;
    if (PG(last_error_type) & fatal_mask) {
        g_fatal_seen = 1;
    }

    return result;
}

/*
 * Boot `entrypoint` inside ONE PHP request and run the lane's loop.
 *
 * The request started here is closed exactly once, at the end, by design. That
 * single line is the difference between this mode and per-request mode, and it is
 * why everything the application allocated at boot survives.
 */
VPHP_API int vphp_worker_run(const char *entrypoint, const vphp_worker_ops *ops) {
    if (!g_engine_running) {
        return VPHP_NO_ENGINE;
    }
    if (!g_attached) {
        return VPHP_NOT_ATTACHED;
    }
    if (!entrypoint || !ops || !ops->take_request || !ops->send_response) {
        set_last_error("vphp_worker_run needs an entrypoint and both callbacks");
        return VPHP_STARTUP_FAILED;
    }
    if (g_worker_active) {
        set_last_error("this thread is already running a worker");
        return VPHP_STARTUP_FAILED;
    }
    if (g_request_active) {
        /* A per-request iteration was left open on this thread. The resident
         * request would then be a second one on top of it, which is the state
         * php_request_startup() documents as invalid. */
        set_last_error("this thread has a request still open; finish it first");
        return VPHP_STARTUP_FAILED;
    }

    worker_reset_iteration();
    g_worker_ops = ops;
    g_worker_generation = 0;
    g_worker_body_source.read_body = vphp_worker_body_read;
    g_worker_body_source.context = NULL;

    /* The request the entrypoint lives in. SG(request_info) is deliberately almost
     * empty: the boot section is not an HTTP request, and a framework that reads
     * $_SERVER there should see what it would see under a CLI-ish bootstrap rather
     * than a stale request from another lane.
     *
     * SG(server_context) stays NULL so sapi_activate() does not try to read a body
     * that does not exist. */
    SG(request_info).request_method = NULL;
    SG(request_info).request_uri = NULL;
    SG(request_info).query_string = NULL;
    SG(request_info).content_type = NULL;
    SG(request_info).cookie_data = NULL;
    SG(request_info).content_length = 0;
    SG(request_info).path_translated = (char *)entrypoint;
    SG(request_info).proto_num = 1001;
    SG(request_info).argc = 0;
    SG(request_info).argv = NULL;
    SG(server_context) = NULL;

    zend_result started = FAILURE;
    zend_try {
        started = php_request_startup();
    } zend_catch {
        started = FAILURE;
    } zend_end_try();

    if (started != SUCCESS) {
        /* A half-started request must be torn down: it is not resident yet, so the
         * argument that forbids the shutdown does not apply here. */
        zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
        g_worker_ops = NULL;
        set_last_error("php_request_startup() failed for the worker entrypoint");
        return VPHP_STARTUP_FAILED;
    }

    g_request_active = 1;
    g_worker_active = 1;

    /* The boot section is not a request and must not be time-limited: a framework
     * bootstrap can legitimately take seconds. take_request() arms a fresh limit
     * per real request instead. */
    vphp_arm_deadline(0);
    EG(timeout_seconds) = 0;

    /* A request startup normally resets these; the resident one has to, once, so
     * the first iteration starts from the state every later one does. */
    SG(sapi_headers).http_response_code = 200;
    SG(headers_sent) = 0;
    SG(request_info).no_headers = 0;

    int result = run_worker_script(entrypoint);

    /* A request the script never answered. The host synthesizes a 500 for it;
     * nothing is sent from here, because the lane is ending and inventing a
     * response from whatever the capture buffer holds would deliver a body the
     * script never produced. A stream left open is truncated explicitly so the
     * host does not wait for the next lane event to end it. */
    if (g_worker_stream_open && g_worker_ops && g_worker_ops->end_response) {
        g_worker_stream_open = 0;
        zend_try {
            g_worker_ops->end_response(0, g_worker_ops->context);
        } zend_catch {
        } zend_end_try();
    }
    g_worker_in_flight = 0;

    g_worker_active = 0;
    g_worker_ops = NULL;

    /* The tail of php_request_shutdown() that this file runs itself, for the same
     * reason run_script()'s caller does: shutdown functions and output buffers
     * execute userland code, and skipping them here would leak whatever the last
     * request left open. Then the ONE resident request ends. */
    zend_try {
        php_call_shutdown_functions();
    } zend_catch { } zend_end_try();
    php_free_shutdown_functions();
    zend_try {
        php_output_end_all();
    } zend_catch { } zend_end_try();

    zend_try { php_request_shutdown(NULL); } zend_catch { } zend_end_try();
    g_request_active = 0;

    worker_reset_iteration();

    return result;
}

VPHP_API int vphp_worker_supported(void) {
    return 1;
}


