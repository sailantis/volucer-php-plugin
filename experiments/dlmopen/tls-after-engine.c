/*
 * The narrowed question: after a PHP engine has started in namespace 1, is static TLS in namespace 2 still
 * usable at all?
 *
 * The evidence so far narrows the failure to exactly this. A second namespace is harmless on its own
 * (`load-load-start-b` works). A second *engine* is what breaks, and it breaks at a TLS read that returns
 * 0x0c60 where a pointer should be. So either:
 *
 *   (a) starting an engine in one namespace corrupts TLS for every other namespace, or
 *   (b) TLS is fine and PHP reads a variable that is not the one it thinks.
 *
 * The test uses no PHP symbols in namespace 2: it loads an ordinary library that owns one initial-exec
 * `__thread` array, and writes then reads it. If that fails *only after* an engine started, the answer is
 * (a), and it is a platform-level finding rather than anything this repository can fix. If it succeeds,
 * the answer is (b), which would mean the shim has a defect worth finding.
 *
 * Usage: ./tls-after-engine <shim.so> <tls-lib.so> <script-dir> --start | --no-start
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
    "GET", "/", "/tmp/x", "/", "HTTP/1.1", "tls-after", "CGI/1.1", "/tmp", "127.0.0.1", "t.test",
};

/* One initial-exec thread-local block, owned by this program rather than by a namespace. A variable in the
 * main executable uses the *local-exec* model, which the loader resolves at link time and never re-places;
 * that makes it a control for "is the thread's TLS healthy at all". */
static __thread char main_block[256];

int main(int argc, char **argv) {
    if (argc < 5) {
        fprintf(stderr, "usage: %s <shim.so> <tls-lib.so> <script-dir> --start|--no-start\n", argv[0]);
        return 2;
    }
    const char *shim = argv[1], *tls_lib = argv[2], *dir = argv[3];
    int do_start = strcmp(argv[4], "--start") == 0;

    printf("== %s\n", do_start ? "--start (an engine runs in namespace 1)" : "--no-start (control)");
    fflush(stdout);

    /* Baseline before anything is loaded, so a later failure is attributable. */
    main_block[0] = 0x5A;
    printf("  main executable local-exec TLS: %s\n", main_block[0] == 0x5A ? "ok" : "BROKEN");
    fflush(stdout);

    void *engine_ns = dlmopen(LM_ID_NEWLM, shim, RTLD_NOW | RTLD_LOCAL);
    if (!engine_ns) {
        printf("  dlmopen(shim) failed: %s\n", dlerror());
        return 1;
    }
    Lmid_t engine_map = -1;
    dlinfo(engine_ns, RTLD_DI_LMID, &engine_map);
    printf("  engine namespace is link map %ld\n", (long)engine_map);
    fflush(stdout);

    if (do_start) {
        int (*start)(void) = (int (*)(void))dlsym(engine_ns, "vphp_engine_start");
        int (*set_ini)(const char *) = (int (*)(const char *))dlsym(engine_ns, "vphp_set_ini_entries");
        int (*attach)(void) = (int (*)(void))dlsym(engine_ns, "vphp_thread_attach");
        int (*exec)(const char *, const request_info *) = NULL;
        const char *(*body)(size_t *) = (const char *(*)(size_t *))dlsym(engine_ns, "vphp_response_body");
        *(void **)(&exec) = dlsym(engine_ns, "vphp_execute");
        set_ini("log_errors=1\ndisplay_startup_errors=0\n");
        printf("  engine start...");
        fflush(stdout);
        if (start() != 0) {
            printf(" FAILED\n");
            return 1;
        }
        printf(" ok\n");
        attach();
        char script[512];
        snprintf(script, sizeof(script), "%s/hello.php", dir);
        request_info info = {
            .method = "GET", .uri = "/", .query_string = "", .path_translated = script,
            .server_keys = keys, .server_vals = vals, .server_count = 10, .timeout_seconds = 5,
        };
        printf("  serving one request in namespace 1...");
        fflush(stdout);
        exec(script, &info);
        size_t len = 0;
        const char *out = body(&len);
        printf(" %.*s", (int)(len > 60 ? 60 : len), out ? out : "");
        fflush(stdout);
    }

    printf("  main executable local-exec TLS after the engine: %s\n",
           main_block[0] == 0x5A ? "ok" : "BROKEN");
    fflush(stdout);

    printf("  dlmopen(tls-lib) into namespace 2...");
    fflush(stdout);
    void *tls_ns = dlmopen(LM_ID_NEWLM, tls_lib, RTLD_NOW | RTLD_LOCAL);
    if (!tls_ns) {
        printf(" REFUSED (%s)\n", dlerror());
        return 1;
    }
    Lmid_t tls_map = -1;
    dlinfo(tls_ns, RTLD_DI_LMID, &tls_map);
    printf(" link map %ld\n", (long)tls_map);
    fflush(stdout);

    int (*set)(int) = (int (*)(int))dlsym(tls_ns, "big_set");
    int (*get)(void) = (int (*)(void))dlsym(tls_ns, "big_get");
    void *(*addr)(void) = (void *(*)(void))dlsym(tls_ns, "big_address");
    if (!set || !get) {
        printf("  dlsym failed: %s\n", dlerror());
        return 1;
    }
    printf("  namespace 2 static TLS at %p: ", addr ? addr() : NULL);
    fflush(stdout);
    set(0x33);
    int back = get();
    printf("wrote 0x33, read 0x%02x %s\n", back, back == 0x33 ? "ok" : "<-- BROKEN");
    return back == 0x33 ? 0 : 1;
}
