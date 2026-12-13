/*
 * One engine, one namespace, nothing else. The split that decides what the finding is.
 *
 * `experiment.c` reaches "A started" and then dies inside B's `php_module_startup`. Two very different
 * explanations fit that:
 *
 *   (a) PHP cannot start in a dlmopen namespace at all. Then the first engine starting was luck, and the
 *       conclusion is about PHP and initial-exec TLS rather than about two engines.
 *   (b) One engine per namespace works, and a *second* namespace breaks it. Then the conclusion is about
 *       glibc's static TLS surplus, which is a bounded resource per process and is documented.
 *
 * This program runs one shim, in one new namespace, and starts it. Run it against each engine in turn; the
 * difference between "8.5 alone works" and "8.5 alone also fails" is the whole finding.
 *
 * It also takes a `--base` flag to load the same shim with plain `dlopen` first, so a failure can be
 * attributed to the namespace rather than to the engine or to the shim.
 *
 * Build: see one-engine.sh. Run: ./one-engine <shim.so> [--base]
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    const char *method;
    const char *uri;
    const char *query_string;
    const char *content_type;
    const char *cookie;
    const char *body;
    size_t body_len;
    const char *path_translated;
    const char *const *server_keys;
    const char *const *server_vals;
    size_t server_count;
    long timeout_seconds;
} request_info;

static const char *const keys[] = {
    "REQUEST_METHOD", "REQUEST_URI", "SCRIPT_FILENAME", "SCRIPT_NAME", "SERVER_PROTOCOL",
    "SERVER_SOFTWARE", "GATEWAY_INTERFACE", "DOCUMENT_ROOT", "REMOTE_ADDR", "HTTP_HOST",
};
static const char *const vals[] = {
    "GET", "/", "/tmp/x", "/", "HTTP/1.1",
    "one-engine", "CGI/1.1", "/tmp", "127.0.0.1", "one-engine.test",
};

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <shim.so> [--base] [script-dir]\n", argv[0]);
        return 2;
    }
    const char *path = argv[1];
    int use_base = argc > 2 && strcmp(argv[2], "--base") == 0;
    const char *dir = argc > 3 ? argv[3] : (argc > 2 && !use_base ? argv[2] : "/tmp");

    void *handle;
    if (use_base) {
        printf("dlopen        %s\n", path);
        handle = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    } else {
        printf("dlmopen NEWLM %s\n", path);
        handle = dlmopen(LM_ID_NEWLM, path, RTLD_NOW | RTLD_LOCAL);
    }
    if (!handle) {
        printf("  FAILED: %s\n", dlerror());
        return 1;
    }
    Lmid_t id = -1;
    dlinfo(handle, RTLD_DI_LMID, &id);
    printf("  link map %ld\n", (long)id);

    const char *(*version)(void) = (const char *(*)(void))dlsym(handle, "vphp_version");
    int (*api)(void) = (int (*)(void))dlsym(handle, "vphp_module_api");
    int (*start)(void) = (int (*)(void))dlsym(handle, "vphp_engine_start");
    void (*stop)(void) = (void (*)(void))dlsym(handle, "vphp_engine_stop");
    const char *(*last_error)(void) = (const char *(*)(void))dlsym(handle, "vphp_last_error");
    int (*set_ini)(const char *) = (int (*)(const char *))dlsym(handle, "vphp_set_ini_entries");
    int (*attach)(void) = (int (*)(void))dlsym(handle, "vphp_thread_attach");
    void (*detach)(void) = (void (*)(void))dlsym(handle, "vphp_thread_detach");
    int (*exec)(const char *, const request_info *) = (int (*)(const char *, const request_info *))dlsym(handle, "vphp_execute");
    int (*finish)(void) = (int (*)(void))dlsym(handle, "vphp_request_finish");
    const char *(*body)(size_t *) = (const char *(*)(size_t *))dlsym(handle, "vphp_response_body");
    const char *(*report)(size_t *) = (const char *(*)(size_t *))dlsym(handle, "vphp_lifecycle_report");
    if (!version || !start || !stop || !body || !exec) {
        printf("  FAILED to bind: %s\n", dlerror());
        return 1;
    }
    printf("  version %s, module api %d\n", version(), api ? api() : -1);

    char ini[1024];
    snprintf(ini, sizeof(ini), "log_errors=1\ndisplay_startup_errors=0\nerror_log=%s/e.log\n", dir);
    if (set_ini) set_ini(ini);

    printf("  starting...\n");
    fflush(stdout);
    int rc = start();
    printf("  start returned %d", rc);
    if (rc != 0 && last_error) printf(" (%s)", last_error());
    printf("\n");
    fflush(stdout);
    if (rc != 0) {
        return 1;
    }

    if (attach && attach() != 0) {
        printf("  thread_attach failed\n");
    }
    size_t len = 0;
    const char *rep = report ? report(&len) : NULL;
    if (rep && len) printf("  report: %.*s\n", (int)(len > 200 ? 200 : len), rep);

    char script[512];
    snprintf(script, sizeof(script), "%s/hello.php", dir);
    FILE *f = fopen(script, "wb");
    if (f) {
        fputs("<?php echo \"served by \", PHP_VERSION, \"\\n\";\n", f);
        fclose(f);
    }
    request_info info = {
        .method = "GET", .uri = "/", .query_string = "", .path_translated = script,
        .server_keys = keys, .server_vals = vals, .server_count = 10, .timeout_seconds = 5,
    };
    int outcome = exec(script, &info);
    const char *out = body(&len);
    printf("  request outcome %d, body: %.*s", outcome, (int)(len > 200 ? 200 : len), out ? out : "");
    if (finish) finish();
    fflush(stdout);

    if (detach) detach();
    stop();
    printf("  stopped cleanly\n");
    return 0;
}
