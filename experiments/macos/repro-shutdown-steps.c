/*
 * Which shutdown step does the restart need?
 *
 * repro-embed-restart.c showed that php_embed_init/php_embed_shutdown survives a second
 * cycle on macOS, even under MallocScribble. The Volucer shim does the same startup but a
 * different shutdown: php_module_shutdown() then sapi_shutdown(), and it never calls
 * tsrm_shutdown(). php_embed_shutdown() does call it (sapi/embed/php_embed.c:263).
 *
 * That is the one structural difference, so this compares the two directly on the same
 * startup path:
 *
 *   both   php_embed_init() -> execute -> php_module_shutdown() -> sapi_shutdown()
 *   tsrm    ... and then tsrm_shutdown()
 *
 * Exit status:
 *   0  both cycles completed
 *   1  a cycle failed cleanly
 *   2  the process died inside a cycle
 */
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <php.h>
#include <sapi/embed/php_embed.h>
#include <main/php_main.h>
#include <TSRM/TSRM.h>

static const char *g_script = NULL;
static int g_do_tsrm = 0;

static void on_alarm(int sig) {
    (void)sig;
    static const char msg[] = "RESULT: cycle never returned (hung or aborted)\n";
    (void)!write(STDERR_FILENO, msg, sizeof(msg) - 1);
    _exit(2);
}

static int run_once(int cycle) {
    fprintf(stderr, "== cycle %d: php_embed_init (start)\n", cycle);
    fflush(stderr);
    if (php_embed_init(1, (char *[]){"repro", NULL}) == FAILURE) {
        fprintf(stderr, "RESULT: cycle %d php_embed_init returned FAILURE\n", cycle);
        return 1;
    }
    fprintf(stderr, "== cycle %d: php_embed_init (returned)\n", cycle);
    fflush(stderr);

    zend_file_handle fh;
    zend_stream_init_filename(&fh, g_script);
    fprintf(stderr, "== cycle %d: php_execute_script\n", cycle);
    fflush(stderr);
    int ok = php_execute_script(&fh);
    zend_destroy_file_handle(&fh);
    fprintf(stderr, "== cycle %d: served, ok=%d\n", cycle, ok);
    fflush(stderr);

    /* php_embed_init() leaves a request open; close it the way the shim does. */
    php_request_shutdown(NULL);

    fprintf(stderr, "== cycle %d: php_module_shutdown\n", cycle);
    fflush(stderr);
    php_module_shutdown();

    fprintf(stderr, "== cycle %d: sapi_shutdown\n", cycle);
    fflush(stderr);
    sapi_shutdown();

    if (g_do_tsrm) {
        fprintf(stderr, "== cycle %d: tsrm_shutdown\n", cycle);
        fflush(stderr);
        tsrm_shutdown();
    }

    fprintf(stderr, "== cycle %d: clean\n", cycle);
    fflush(stderr);
    return ok ? 0 : 1;
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: %s <script.php> <tsrm|notsrm>\n", argv[0]);
        return 1;
    }
    g_script = argv[1];
    g_do_tsrm = strcmp(argv[2], "tsrm") == 0;

    signal(SIGALRM, on_alarm);

    for (int cycle = 1; cycle <= 2; cycle++) {
        alarm(20);
        int rc = run_once(cycle);
        alarm(0);
        if (rc != 0) {
            return rc;
        }
    }

    fprintf(stderr, "RESULT: both cycles completed (%s)\n", argv[2]);
    return 0;
}
