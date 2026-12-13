/*
 * Two engines, several orderings, to find *which step* the second one breaks on.
 *
 * What is established so far:
 *   - one engine in one dlmopen namespace works, for both 8.5.13 and 8.4.24;
 *   - a second namespace crashes inside `php_module_startup`, at a TLS read with a garbage base;
 *   - the same engine twice fails the same way, so it is not about two *different* engines;
 *   - a plain `__thread` in a namespace works, initial-exec works, and a dependency's initial-exec
 *     `__thread` works in four namespaces -- so it is not a TLS-model limit;
 *   - raising `glibc.rtld.optional_static_tls` to 1 MiB does not change the outcome.
 *
 * So the remaining variable is *ordering*: does the second namespace fail because it is created late, or
 * because two engines are running at once? The orderings below separate those.
 *
 *   load-load-start-start   both namespaces exist before either engine touches process state
 *   load-start-load-start   the original: the second namespace is created after the first engine started
 *   load-start-stop-load-start  a namespace created after an engine ran and shut down
 *   start-stop               one engine, started and stopped, as a control for the sequence
 *
 * Each run is a separate process, so a crash in one ordering does not hide the next.
 *
 * Build: see orderings.sh. Run: ./orderings <shim-a.so> <shim-b.so> <script-dir> <ordering>
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    const char *method, *uri, *query_string, *content_type, *cookie, *body;
    size_t body_len;
    const char *path_translated;
    const char *const *server_keys, *const *server_vals;
    size_t server_count;
    long timeout_seconds;
} request_info;

static const char *const keys[] = {
    "REQUEST_METHOD", "REQUEST_URI", "SCRIPT_FILENAME", "SCRIPT_NAME", "SERVER_PROTOCOL",
    "SERVER_SOFTWARE", "GATEWAY_INTERFACE", "DOCUMENT_ROOT", "REMOTE_ADDR", "HTTP_HOST",
};
static const char *const vals[] = {
    "GET", "/", "/tmp/x", "/", "HTTP/1.1", "orderings", "CGI/1.1", "/tmp", "127.0.0.1", "o.test",
};

typedef struct {
    void *handle;
    const char *label;
    const char *(*version)(void);
    int (*start)(void);
    void (*stop)(void);
    const char *(*last_error)(void);
    int (*set_ini)(const char *);
    int (*attach)(void);
    void (*detach)(void);
    int (*exec)(const char *, const request_info *);
    int (*finish)(void);
    const char *(*body)(size_t *);
} engine;

static int load(engine *e, const char *path, const char *label) {
    memset(e, 0, sizeof(*e));
    e->label = label;
    e->handle = dlmopen(LM_ID_NEWLM, path, RTLD_NOW | RTLD_LOCAL);
    if (!e->handle) {
        printf("  %s: dlmopen FAILED: %s\n", label, dlerror());
        return 0;
    }
    Lmid_t id = -1;
    dlinfo(e->handle, RTLD_DI_LMID, &id);
    e->version = (const char *(*)(void))dlsym(e->handle, "vphp_version");
    e->start = (int (*)(void))dlsym(e->handle, "vphp_engine_start");
    e->stop = (void (*)(void))dlsym(e->handle, "vphp_engine_stop");
    e->last_error = (const char *(*)(void))dlsym(e->handle, "vphp_last_error");
    e->set_ini = (int (*)(const char *))dlsym(e->handle, "vphp_set_ini_entries");
    e->attach = (int (*)(void))dlsym(e->handle, "vphp_thread_attach");
    e->detach = (void (*)(void))dlsym(e->handle, "vphp_thread_detach");
    e->exec = (int (*)(const char *, const request_info *))dlsym(e->handle, "vphp_execute");
    e->finish = (int (*)(void))dlsym(e->handle, "vphp_request_finish");
    e->body = (const char *(*)(size_t *))dlsym(e->handle, "vphp_response_body");
    if (!e->version || !e->start || !e->stop) {
        printf("  %s: bind FAILED: %s\n", label, dlerror());
        return 0;
    }
    printf("  %s: link map %ld, php %s\n", label, (long)id, e->version());
    fflush(stdout);
    return 1;
}

static int start(engine *e, const char *dir) {
    char ini[512];
    snprintf(ini, sizeof(ini), "log_errors=1\ndisplay_startup_errors=0\nerror_log=%s/%s.log\n", dir, e->label);
    e->set_ini(ini);
    printf("  %s: starting...\n", e->label);
    fflush(stdout);
    int rc = e->start();
    printf("  %s: start -> %d%s%s\n", e->label, rc, rc ? " (" : "", rc ? e->last_error() : "");
    if (rc) {
        printf(")\n");
        fflush(stdout);
        return 0;
    }
    fflush(stdout);
    if (e->attach) e->attach();
    return 1;
}

static void serve(engine *e, const char *dir) {
    char script[512];
    snprintf(script, sizeof(script), "%s/hello.php", dir);
    request_info info = {
        .method = "GET", .uri = "/", .query_string = "", .path_translated = script,
        .server_keys = keys, .server_vals = vals, .server_count = 10, .timeout_seconds = 5,
    };
    printf("  %s: request...\n", e->label);
    fflush(stdout);
    int outcome = e->exec(script, &info);
    size_t len = 0;
    const char *body = e->body(&len);
    printf("  %s: outcome %d, body %.*s", e->label, outcome, (int)(len > 120 ? 120 : len), body ? body : "");
    if (e->finish) e->finish();
    printf("\n");
    fflush(stdout);
}

static void stop(engine *e) {
    printf("  %s: stopping...\n", e->label);
    fflush(stdout);
    if (e->detach) e->detach();
    e->stop();
    printf("  %s: stopped\n", e->label);
    fflush(stdout);
}

int main(int argc, char **argv) {
    if (argc < 5) {
        fprintf(stderr, "usage: %s <shim-a.so> <shim-b.so> <script-dir> <ordering>\n", argv[0]);
        return 2;
    }
    const char *path_a = argv[1], *path_b = argv[2], *dir = argv[3], *order = argv[4];
    engine a, b;
    printf("== ordering %s\n", order);

    if (strcmp(order, "load-load-start-start") == 0) {
        if (!load(&a, path_a, "A") || !load(&b, path_b, "B")) return 1;
        if (!start(&a, dir)) return 1;
        if (!start(&b, dir)) return 1;
        serve(&a, dir);
        serve(&b, dir);
        stop(&b);
        stop(&a);
    } else if (strcmp(order, "load-load-start-b") == 0) {
        /* Both namespaces exist, but only B's engine ever starts. This splits the two remaining
         * explanations: if B works here, the poison is "an engine ran in another namespace"; if B still
         * fails, the poison is "a second namespace exists at all". */
        if (!load(&a, path_a, "A") || !load(&b, path_b, "B")) return 1;
        if (!start(&b, dir)) return 1;
        serve(&b, dir);
        stop(&b);
    } else if (strcmp(order, "load-start-load-start") == 0) {
        if (!load(&a, path_a, "A")) return 1;
        if (!start(&a, dir)) return 1;
        if (!load(&b, path_b, "B")) return 1;
        if (!start(&b, dir)) return 1;
        serve(&a, dir);
        serve(&b, dir);
        stop(&b);
        stop(&a);
    } else if (strcmp(order, "load-start-stop-load-start") == 0) {
        if (!load(&a, path_a, "A")) return 1;
        if (!start(&a, dir)) return 1;
        serve(&a, dir);
        stop(&a);
        if (!load(&b, path_b, "B")) return 1;
        if (!start(&b, dir)) return 1;
        serve(&b, dir);
        stop(&b);
    } else if (strcmp(order, "start-stop") == 0) {
        if (!load(&a, path_a, "A")) return 1;
        if (!start(&a, dir)) return 1;
        serve(&a, dir);
        stop(&a);
    } else {
        fprintf(stderr, "unknown ordering %s\n", order);
        return 2;
    }

    printf("  all done\n");
    return 0;
}
