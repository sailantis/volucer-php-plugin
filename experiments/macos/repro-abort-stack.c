/*
 * Print the stack at the moment the second startup dies.
 *
 * This is repro-shutdown-steps.c's `notsrm` mode -- php_module_shutdown + sapi_shutdown with
 * no tsrm_shutdown, i.e. what the Volucer shim does -- plus a SIGABRT handler that walks the
 * stack with backtrace(3) before exiting. libmalloc prints its own diagnostic first, then
 * aborts, so the handler runs with the corrupt state still on the stack.
 *
 * No Volucer code is involved.
 */
#include <execinfo.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <php.h>
#include <sapi/embed/php_embed.h>
#include <main/php_main.h>

static const char *g_script = NULL;

static void on_abort(int sig) {
    (void)sig;
    /* Async-signal-safe-ish: write(2) and backtrace_symbols_fd only. */
    static const char hdr[] = "\n== STACK AT ABORT ==\n";
    (void)!write(STDERR_FILENO, hdr, sizeof(hdr) - 1);
    void *frames[64];
    int n = backtrace(frames, 64);
    backtrace_symbols_fd(frames, n, STDERR_FILENO);
    _exit(134);
}

static void on_alarm(int sig) {
    (void)sig;
    static const char msg[] = "RESULT: cycle never returned\n";
    (void)!write(STDERR_FILENO, msg, sizeof(msg) - 1);
    _exit(2);
}

static int run_once(int cycle) {
    if (php_embed_init(1, (char *[]){"repro", NULL}) == FAILURE) {
        fprintf(stderr, "RESULT: cycle %d php_embed_init returned FAILURE\n", cycle);
        return 1;
    }

    zend_file_handle fh;
    zend_stream_init_filename(&fh, g_script);
    int ok = php_execute_script(&fh);
    zend_destroy_file_handle(&fh);
    fprintf(stderr, "== cycle %d: served, ok=%d\n", cycle, ok);
    fflush(stderr);

    php_request_shutdown(NULL);
    php_module_shutdown();
    sapi_shutdown();

    fprintf(stderr, "== cycle %d: clean\n", cycle);
    fflush(stderr);
    return ok ? 0 : 1;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <script.php>\n", argv[0]);
        return 1;
    }
    g_script = argv[1];

    signal(SIGABRT, on_abort);
    signal(SIGALRM, on_alarm);

    for (int cycle = 1; cycle <= 2; cycle++) {
        fprintf(stderr, "== cycle %d starting\n", cycle);
        fflush(stderr);
        alarm(20);
        int rc = run_once(cycle);
        alarm(0);
        if (rc != 0) {
            return rc;
        }
    }
    fprintf(stderr, "RESULT: both cycles completed\n");
    return 0;
}
