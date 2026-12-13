/*
 * Is starting an embedded PHP engine twice in one process supported?
 *
 * This program contains NO Volucer code. It calls only the public embed SAPI:
 *
 *     php_embed_init()  ->  execute a script  ->  php_embed_shutdown()
 *     php_embed_init()  ->  execute a script  ->  php_embed_shutdown()
 *
 * php_embed_shutdown() is the only public way to tear an embedded engine down,
 * and it ends with tsrm_shutdown(). The question this answers is whether a
 * second cycle is legal, or whether it reads memory the first cycle freed.
 *
 * Build with run-repro-embed.sh. Exit status:
 *   0  both cycles completed
 *   1  a cycle failed cleanly (returned FAILURE)
 *   2  the process died inside a cycle -- the caller's alarm fired, or it
 *      aborted. Under MallocScribble a libmalloc abort names the bad request.
 */
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <php.h>
#include <sapi/embed/php_embed.h>
#include <main/php_main.h>

static const char *g_script = NULL;

static void on_alarm(int sig) {
    (void)sig;
    /* write(2) rather than printf: the process is being killed and the point is
     * to say where it was, not to run stdio. */
    static const char msg[] = "RESULT: cycle never returned (hung or aborted)\n";
    (void)!write(STDERR_FILENO, msg, sizeof(msg) - 1);
    _exit(2);
}

static int run_once(int cycle) {
    fprintf(stderr, "== cycle %d: php_embed_init\n", cycle);
    fflush(stderr);

    /* php_embed_init() already runs php_request_startup(), so this cycle has a live
     * request from here on. Starting a second one would be my bug, not PHP's. */
    if (php_embed_init(1, (char *[]){"repro", NULL}) == FAILURE) {
        fprintf(stderr, "RESULT: cycle %d php_embed_init returned FAILURE\n", cycle);
        return 1;
    }

    zend_file_handle fh;
    zend_stream_init_filename(&fh, g_script);
    fprintf(stderr, "== cycle %d: php_execute_script %s\n", cycle, g_script);
    fflush(stderr);
    int ok = php_execute_script(&fh);
    zend_destroy_file_handle(&fh);

    fprintf(stderr, "== cycle %d: request done, ok=%d\n", cycle, ok);
    fflush(stderr);

    fprintf(stderr, "== cycle %d: php_embed_shutdown\n", cycle);
    fflush(stderr);
    php_embed_shutdown();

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

    signal(SIGALRM, on_alarm);

    for (int cycle = 1; cycle <= 2; cycle++) {
        /* Generous: a hang here is the finding, not a slow machine. */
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
