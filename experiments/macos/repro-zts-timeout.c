/* Minimal ZTS reproducer: is a per-request deadline really per-request on a platform without
 * ZEND_MAX_EXECUTION_TIMERS (i.e. everything except Linux and FreeBSD)?
 *
 * Zend/Zend.m4:
 *     AS_CASE([$host_alias], [*linux*|*freebsd*],, [ZEND_MAX_EXECUTION_TIMERS=no])
 *
 * so on macOS a ZTS build falls back to Zend/zend_execute_API.c's
 *
 *     #elif defined(HAVE_SETITIMER) ... setitimer(ITIMER_PROF, ...)
 *
 * which is ONE timer for the whole *process*, while Linux gets
 * `timer_create(CLOCK_BOOTTIME, SIGEV_THREAD_ID, SIGRTMIN)` -- one per thread.
 *
 * Thread A asks for a one-second budget. Thread B serves ordinary requests that carry no budget at
 * all. Two things are then possible, and both are what this program reports:
 *
 *   CANCELLED - php_execute_script() re-arms the process-wide timer from the *shared*
 *               `max_execution_time` INI value, and php_request_shutdown() disarms it, so B's
 *               ordinary request wipes out the deadline A asked for. A runs until the outer
 *               patience alarm gives up on it.
 *   MISDELIVERED - the signal lands on a thread that never asked for one, so the fatal names A's
 *               script but is raised on B, or vice versa. `PG(last_error_message)` is per-thread,
 *               which is how the mismatch is visible at all.
 *
 * Both are measured by which thread's `PG(last_error_message)` carries the fatal.
 *
 * Build (against a shared ZTS embed SDK):
 *   cc -O1 -o repro repro-zts-timeout.c -I$SDK/include -I$SDK/include/main -I$SDK/include/Zend \
 *      -I$SDK/include/TSRM -I$SDK/include/sapi -DZTS=1 -L$SDK/lib -lphp \
 *      -Wl,-rpath,$SDK/lib -lpthread
 *
 * Run:  ./repro
 *   exit 0 - A's deadline fired while B was serving; no cross-thread delivery observed
 *   exit 1 - the deadline never fired (cancelled)
 *   exit 3 - the fatal was raised on a thread that did not arm it
 */
#include <php.h>
#include <sapi/embed/php_embed.h>
#include <main/SAPI.h>
#include <main/php_main.h>
#include <main/php_ini.h>
#include <Zend/zend.h>
#include <Zend/zend_execute.h>

#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define DEADLINE_SECONDS 1
#define PATIENCE_SECONDS 10
/* Different from A's, so an overwritten process-wide timer is observable as a change in when A
 * dies, and a mis-delivered one names the wrong budget. */
#define B_DEADLINE_SECONDS 5

static const char *SLOW_PHP = "<?php while (1) { $x = 1 + 1; }";
static const char *FAST_PHP = "<?php usleep(1000);";

static char slow_path[512];
static char fast_path[512];

static volatile int a_finished = 0;
static volatile long b_requests = 0;
/* Which thread's request carried the execution-timeout fatal. -1 = neither, 0 = A, 1 = B. */
static volatile int timeout_saw_by = -1;

/* Did *this* thread's request end in PHP's execution-timeout fatal?
 *
 * Not by catching the bailout: `php_execute_script_ex()` wraps its own body in
 * `zend_try`/`zend_catch` (main/main.c), so PHP absorbs the longjmp and an outer `zend_catch` never
 * runs. An earlier version of this program concluded "finished without timing out" on *both*
 * platforms because of that -- a broken detector, not a platform difference. `PG(last_error_*)` is
 * what php-fpm and any host reads, and it is per-thread.
 */
static int saw_execution_timeout(void) {
    if (!(PG(last_error_type)
          & (E_ERROR | E_CORE_ERROR | E_COMPILE_ERROR | E_USER_ERROR | E_RECOVERABLE_ERROR
             | E_PARSE))) {
        return 0;
    }
    return PG(last_error_message) != NULL
        && strncmp(ZSTR_VAL(PG(last_error_message)), "Maximum execution time of", 25) == 0;
}

static void setup_request(const char *name) {
    SG(request_info).request_method = "GET";
    SG(request_info).request_uri = (char *)name;
    SG(request_info).query_string = NULL;
    SG(request_info).content_type = NULL;
    SG(request_info).cookie_data = NULL;
    SG(request_info).content_length = 0;
    SG(request_info).path_translated = (char *)name;
    SG(request_info).proto_num = 1001;
    SG(request_info).argc = 0;
    SG(request_info).argv = NULL;
    SG(server_context) = NULL;
    SG(sapi_headers).http_response_code = 200;
    SG(headers_sent) = 0;
}

static void *thread_a(void *arg) {
    (void)arg;
#ifdef ZTS
    ts_resource(0);
#endif
    setup_request("a.php");
    if (php_request_startup() != SUCCESS) {
        fprintf(stderr, "A: request startup failed\n");
        return NULL;
    }
    /* What a host asks for: "this request has a one second budget". */
    zend_set_timeout(DEADLINE_SECONDS, 1);

    zend_file_handle primary;
    zend_stream_init_filename(&primary, slow_path);
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    /* php_execute_script() also arms the timer from INI_INT("max_execution_time") -- the shared
     * directive -- which is the mechanism that lets another thread's request redefine this one's
     * deadline. */
    php_execute_script(&primary);
    zend_destroy_file_handle(&primary);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    long elapsed_ms = (long)(t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;

    if (saw_execution_timeout() && timeout_saw_by < 0) {
        timeout_saw_by = 0;
    }
    a_finished = 1;
    /* The number that matters: A asked for DEADLINE_SECONDS and reports what it actually got. */
    fprintf(stderr, "A: %s after %ld ms (asked for %d s)\n",
            saw_execution_timeout() ? "timed out" : "ran to completion", elapsed_ms,
            DEADLINE_SECONDS);
    php_request_shutdown(NULL);
    return NULL;
}

static void *thread_b(void *arg) {
    (void)arg;
#ifdef ZTS
    ts_resource(0);
#endif
    while (!a_finished) {
        setup_request("b.php");
        if (php_request_startup() != SUCCESS) {
            break;
        }
        zend_file_handle primary;
        zend_stream_init_filename(&primary, fast_path);
        php_execute_script(&primary);
        zend_destroy_file_handle(&primary);
        /* **The other request arms a *different* deadline.** On Linux that is a second per-thread
         * timer and A keeps its one second. On a platform without per-thread timers it is the SAME
         * ITIMER_PROF, so this call replaces A's one-second countdown with five seconds -- or, if A
         * already fired and was re-armed, with a fresh one. A host that supports per-request
         * timeouts will naturally do this: it is one `zend_set_timeout()` per request. */
        zend_set_timeout(B_DEADLINE_SECONDS, 1);
        if (saw_execution_timeout() && timeout_saw_by < 0) {
            timeout_saw_by = 1;
            fprintf(stderr, "B: the execution-timeout fatal landed on a thread that armed a "
                            "%d second deadline, not the 1 second one that fired\n",
                    B_DEADLINE_SECONDS);
        }
        /* Disarms the process-wide timer A asked for, on this platform. */
        php_request_shutdown(NULL);
        b_requests++;
    }
    return NULL;
}

int main(void) {
    const char *tmp = getenv("TMPDIR");
    if (!tmp || !*tmp) {
        tmp = "/tmp";
    }
    snprintf(slow_path, sizeof(slow_path), "%s/repro-a.php", tmp);
    snprintf(fast_path, sizeof(fast_path), "%s/repro-b.php", tmp);
    FILE *fa = fopen(slow_path, "w");
    FILE *fb = fopen(fast_path, "w");
    if (!fa || !fb) {
        fprintf(stderr, "cannot write the scripts\n");
        return 2;
    }
    fputs(SLOW_PHP, fa);
    fputs(FAST_PHP, fb);
    fclose(fa);
    fclose(fb);

    if (php_embed_init(0, NULL) != SUCCESS) {
        fprintf(stderr, "embed init failed\n");
        return 2;
    }
    /* Report the mechanism, not just the outcome: this is the difference the report is about. */
    fprintf(stderr, "engine: php %s, ZTS=%d, max_execution_time=%s\n", PHP_VERSION,
#ifdef ZTS
            1,
#else
            0,
#endif
            INI_STR("max_execution_time"));

    /* Never let the bug hang this program silently: A must not be able to run forever. */
    alarm(PATIENCE_SECONDS);

    pthread_t a, b;
    pthread_create(&b, NULL, thread_b, NULL);
    usleep(100000); /* let B get going first, so A is not the only request around */
    pthread_create(&a, NULL, thread_a, NULL);

    pthread_join(a, NULL);
    alarm(0);
    a_finished = 1;
    pthread_join(b, NULL);

    fprintf(stderr, "B served %ld requests meanwhile\n", b_requests);
    php_embed_shutdown();

    if (timeout_saw_by == 1) {
        printf("RESULT: MISDELIVERED - the fatal was raised on a thread that armed no deadline\n");
        return 3;
    }
    if (timeout_saw_by == 0) {
        printf("RESULT: the deadline fired on the thread that armed it\n");
        return 0;
    }
    printf("RESULT: CANCELLED - the deadline never fired\n");
    return 1;
}
