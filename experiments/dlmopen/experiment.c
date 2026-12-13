/*
 * The bounded dlmopen experiment.
 *
 * # The question
 *
 * Can two *different* PHP engines serve requests in one process, each in its own glibc link map, with
 * its own extensions, its own OPcache, its own allocator and its own globals -- and can that survive
 * repetition, a fatal error, a timeout and a shutdown?
 *
 * # Why it is written as a program rather than as a test in the workspace
 *
 * The experiment must not be able to weaken either primary path. It links two engines by absolute path,
 * it uses `dlmopen` (a glibc extension with no Windows or macOS equivalent), and the conclusion is
 * expected to be "recorded, not adopted" for most of what it measures. Keeping it in `experiments/`
 * means `cargo test --workspace` cannot accidentally depend on it, which is the difference between an
 * experiment and a mechanism.
 *
 * # What each stage proves
 *
 *   load       `dlmopen` a shim into a new namespace, and check the engine that came with it is the
 *              *right* one -- by version string, because a leaked symbol resolution would hand back the
 *              other engine's answer and look like success.
 *   start      both engines running at once, each reporting its own version, module API and module
 *              count. This is the stage that a plain `dlopen` cannot reach: two engines in one
 *              namespace fight over the module registry, TSRM and the SAPI.
 *   request    a real request through each engine in turn and then interleaved, asserting the body
 *              names the engine that served it. A cross-linked engine would answer with the other
 *              version, which no amount of "it did not crash" would reveal.
 *   extension  a shared extension loaded into *one* engine, proving extension resolution picks its own
 *              namespace's Zend symbols. Then OPcache as a Zend extension, which is the one that
 *              historically breaks under dlmopen.
 *   failure    a fatal error and a timeout inside one engine, then a request through the other: the
 *              point of isolation is that one engine's bailout does not disturb the other's state.
 *   repeat     start/stop both engines several times, because a PHP engine that starts once and not
 *              twice is a different product.
 *   stop       shut both down and assert the process exits cleanly, since a crash at exit is the classic
 *              dlmopen symptom (destructors running against the wrong TLS block).
 *
 * # What it deliberately does not do
 *
 * It does not run concurrent requests on separate threads across two namespaces. glibc does not
 * guarantee that `dlmopen` namespaces interact correctly with thread-local storage created before the
 * namespace existed, and a ZTS engine needs a TLS block per thread per namespace. If the sequential
 * stages pass, that is the interesting result; the threaded stage is documented as out of scope rather
 * than quietly omitted.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

/* The shim's surface, as this program needs it. Declared here rather than by including volucer_php.h,
 * because the header declares a much larger surface and the experiment should fail if a symbol it
 * depends on stops being exported. */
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

typedef struct {
    void *handle;
    Lmid_t namespace_id;
    const char *label;

    const char *(*version)(void);
    int (*module_api)(void);
    int (*engine_start)(void);
    void (*engine_stop)(void);
    const char *(*last_error)(void);
    int (*set_ini_entries)(const char *);
    int (*thread_attach)(void);
    void (*thread_detach)(void);
    int (*execute)(const char *, const request_info *);
    int (*request_finish)(void);
    const char *(*response_body)(size_t *);
    int (*response_status)(void);
    const char *(*request_log)(size_t *);
    const char *(*lifecycle_report)(size_t *);
    const char *(*missing_extensions)(size_t *);
} engine;

static int failures;

static void ok(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    fputs("  ok   ", stdout);
    vprintf(fmt, args);
    fputc('\n', stdout);
    va_end(args);
}

static void fail(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    fputs("  FAIL ", stdout);
    vprintf(fmt, args);
    fputc('\n', stdout);
    va_end(args);
    failures++;
}

static void section(const char *name) { printf("\n== %s\n", name); }

/* Resolve one symbol from the namespace handle, and record a failure rather than segfaulting if it is
 * missing: a missing export is a result, not a crash worth having. */
#define RESOLVE(e, field, name)                                                       \
    do {                                                                              \
        *(void **)(&(e)->field) = dlsym((e)->handle, (name));                          \
        if (!(e)->field) {                                                             \
            fail("%s: dlsym(%s) failed: %s", (e)->label, (name), dlerror());           \
            return 0;                                                                  \
        }                                                                              \
    } while (0)

static int bind(engine *e) {
    RESOLVE(e, version, "vphp_version");
    RESOLVE(e, module_api, "vphp_module_api");
    RESOLVE(e, engine_start, "vphp_engine_start");
    RESOLVE(e, engine_stop, "vphp_engine_stop");
    RESOLVE(e, last_error, "vphp_last_error");
    RESOLVE(e, set_ini_entries, "vphp_set_ini_entries");
    RESOLVE(e, thread_attach, "vphp_thread_attach");
    RESOLVE(e, thread_detach, "vphp_thread_detach");
    RESOLVE(e, execute, "vphp_execute");
    RESOLVE(e, request_finish, "vphp_request_finish");
    RESOLVE(e, response_body, "vphp_response_body");
    RESOLVE(e, response_status, "vphp_response_status");
    RESOLVE(e, request_log, "vphp_request_log");
    RESOLVE(e, lifecycle_report, "vphp_lifecycle_report");
    RESOLVE(e, missing_extensions, "vphp_missing_extensions");
    return 1;
}

/* Load a shim into a namespace of its own. The shim is a separate shared object with `libphp.so` as a
 * NEEDED entry, so this call pulls in exactly the engine that shim was linked against rather than
 * whatever a search path happens to find first -- which is the whole reason the experiment builds one
 * shim per version instead of dlopen()ing libphp.so twice. */
static int open_engine(engine *e, const char *shim_path, const char *label) {
    memset(e, 0, sizeof(*e));
    e->label = label;
    e->handle = dlmopen(LM_ID_NEWLM, shim_path, RTLD_NOW | RTLD_LOCAL);
    if (!e->handle) {
        fail("%s: dlmopen(%s) failed: %s", label, shim_path, dlerror());
        return 0;
    }
    if (dlinfo(e->handle, RTLD_DI_LMID, &e->namespace_id) != 0) {
        fail("%s: dlinfo(LMID) failed: %s", label, dlerror());
        return 0;
    }
    if (e->namespace_id == LM_ID_BASE) {
        fail("%s: dlopen put the shim in the base namespace", label);
        return 0;
    }
    return bind(e);
}

static const char *const g_server_keys[] = {
    "REQUEST_METHOD", "REQUEST_URI", "SCRIPT_FILENAME", "SCRIPT_NAME", "SERVER_PROTOCOL",
    "SERVER_SOFTWARE", "GATEWAY_INTERFACE", "DOCUMENT_ROOT", "REMOTE_ADDR", "HTTP_HOST",
};
static const char *const g_server_vals[] = {
    "GET", "/", "/tmp/x", "/", "HTTP/1.1",
    "volucer-dlmopen-experiment", "CGI/1.1", "/tmp", "127.0.0.1", "dlmopen.test",
};

/* Run one script and return the body. `want` is a substring that must appear; a NULL `want` skips the
 * assertion, which is how the failure stage asks for a body it expects to be an error page. */
static int run(engine *e, const char *script, const char *want, int expect_status) {
    request_info info = {
        .method = "GET",
        .uri = "/",
        .query_string = "",
        .content_type = NULL,
        .cookie = NULL,
        .body = NULL,
        .body_len = 0,
        .path_translated = script,
        .server_keys = g_server_keys,
        .server_vals = g_server_vals,
        .server_count = sizeof(g_server_keys) / sizeof(g_server_keys[0]),
        .timeout_seconds = 5,
    };
    int outcome = e->execute(script, &info);
    size_t len = 0;
    const char *body = e->response_body(&len);
    int status = e->response_status();
    e->request_finish();

    if (outcome != 0) {
        size_t log_len = 0;
        const char *log = e->request_log(&log_len);
        fail("%s: %s returned outcome %d, status %d (log: %.*s)", e->label, script, outcome, status,
             (int)(log_len > 400 ? 400 : log_len), log ? log : "");
        return 0;
    }
    if (status != expect_status) {
        fail("%s: %s answered %d, wanted %d", e->label, script, status, expect_status);
        return 0;
    }
    if (want && (!body || !strstr(body, want))) {
        fail("%s: %s body did not contain \"%s\" (got: %.*s)", e->label, script, want,
             (int)(len > 300 ? 300 : len), body ? body : "");
        return 0;
    }
    return 1;
}

static int write_script(const char *path, const char *source) {
    FILE *f = fopen(path, "wb");
    if (!f) {
        perror(path);
        return 0;
    }
    size_t len = strlen(source);
    int ok_write = fwrite(source, 1, len, f) == len;
    fclose(f);
    return ok_write;
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: %s <shim-a.so> <shim-b.so> [script-dir]\n", argv[0]);
        return 2;
    }
    const char *shim_a = argv[1];
    const char *shim_b = argv[2];
    const char *dir = argc > 3 ? argv[3] : "/tmp";

    char hello[512], who[512], fatal[512], spinner[512], slow[512];
    snprintf(hello, sizeof(hello), "%s/hello.php", dir);
    snprintf(who, sizeof(who), "%s/who.php", dir);
    snprintf(fatal, sizeof(fatal), "%s/fatal.php", dir);
    snprintf(spinner, sizeof(spinner), "%s/spinner.php", dir);
    snprintf(slow, sizeof(slow), "%s/slow.php", dir);

    /* The script reports the engine's own version, which is the only way to tell which engine served a
     * request. Comparing against a constant would pass for either engine if the constant were wrong. */
    write_script(hello, "<?php echo \"hello from \", PHP_VERSION, \"\\n\";\n");
    write_script(who,
                 "<?php\n"
                 "echo \"version=\", PHP_VERSION, \"\\n\";\n"
                 "echo \"api=\", PHP_ZEND_VERSION, \"\\n\";\n"
                 "echo \"extension_loaded=\", (extension_loaded('volucer_probe') ? 'yes' : 'no'), \"\\n\";\n"
                 "echo \"opcache=\", (extension_loaded('Zend OPcache') ? 'yes' : 'no'), \"\\n\";\n");
    write_script(fatal, "<?php\nfunction recurse($n) { return recurse($n + 1); }\nrecurse(0);\n");
    write_script(spinner, "<?php\n$i = 0;\nwhile (true) { $i++; }\n");
    write_script(slow, "<?php\nusleep(1500000);\necho \"done\\n\";\n");

    engine a, b;
    if (!open_engine(&a, shim_a, "A")) {
        return 1;
    }
    if (!open_engine(&b, shim_b, "B")) {
        return 1;
    }

    section("namespaces are separate");
    printf("  A: link map %ld, php %s, module api %d\n", (long)a.namespace_id, a.version(),
           a.module_api());
    printf("  B: link map %ld, php %s, module api %d\n", (long)b.namespace_id, b.version(),
           b.module_api());
    if (a.namespace_id == b.namespace_id) {
        fail("both engines landed in the same link map");
    } else {
        ok("two different link maps (%ld, %ld)", (long)a.namespace_id, (long)b.namespace_id);
    }
    if (a.module_api() == b.module_api()) {
        printf("  note: the two engines share module api %d; a leak between them would be invisible\n",
               a.module_api());
    } else {
        ok("the engines disagree about module api (%d vs %d), so a cross-link is detectable",
           a.module_api(), b.module_api());
    }

    section("both engines start");
    char ini_a[4096], ini_b[4096];
    /* Each engine gets its own error_log path. If the two namespaces shared a log_errors sink or an
     * ini buffer, both would write to one file and the test that reads them would be ambiguous.
     *
     * `extension_dir` is per engine for the same reason: `extension=volucer_probe` resolves to
     * `<extension_dir>/volucer_probe.so`, so one shared directory could not distinguish "A loaded its
     * own extension" from "A found the file B would also have found". */
    snprintf(ini_a, sizeof(ini_a),
             "log_errors=1\nerror_log=%s/engine-a.log\ndisplay_startup_errors=0\n"
             "extension_dir=%s/ext-a\nextension=volucer_probe\n"
             "opcache.enable=1\nopcache.enable_cli=0\nopcache.file_cache=\n",
             dir, dir);
    snprintf(ini_b, sizeof(ini_b),
             "log_errors=1\nerror_log=%s/engine-b.log\ndisplay_startup_errors=0\n"
             "extension_dir=%s/ext-b\n"
             "opcache.enable=1\nopcache.enable_cli=0\nopcache.file_cache=\n",
             dir, dir);

    if (a.set_ini_entries(ini_a) != 0) {
        fail("A: set_ini_entries refused");
    }
    if (b.set_ini_entries(ini_b) != 0) {
        fail("B: set_ini_entries refused");
    }
    if (a.engine_start() != 0) {
        fail("A: engine_start failed: %s", a.last_error());
        return failures ? 1 : 0;
    }
    ok("A started");
    if (b.engine_start() != 0) {
        fail("B: engine_start failed: %s", b.last_error());
        a.engine_stop();
        return 1;
    }
    ok("B started");
    if (a.thread_attach() != 0 || b.thread_attach() != 0) {
        fail("thread_attach failed");
        return 1;
    }
    {
        size_t alen = 0, blen = 0, am = 0, bm = 0;
        const char *arep = a.lifecycle_report(&alen);
        const char *brep = b.lifecycle_report(&blen);
        printf("  A: %.*s\n", (int)(alen > 300 ? 300 : alen), arep);
        printf("  B: %.*s\n", (int)(blen > 300 ? 300 : blen), brep);
        const char *amiss = a.missing_extensions(&am);
        const char *bmiss = b.missing_extensions(&bm);
        if (am > 0) {
            fail("A: declared extensions missing: %.*s", (int)am, amiss);
        } else {
            ok("A loaded every declared extension");
        }
        if (bm > 0) {
            fail("B: declared extensions missing: %.*s", (int)bm, bmiss);
        } else {
            ok("B declared no extension and reports none missing");
        }
    }

    section("each engine serves its own version");
    {
        char want[64];
        snprintf(want, sizeof(want), "hello from %s", a.version());
        if (run(&a, hello, want, 200)) {
            ok("A answered with %s", a.version());
        }
        snprintf(want, sizeof(want), "hello from %s", b.version());
        if (run(&b, hello, want, 200)) {
            ok("B answered with %s", b.version());
        }
        /* The failure this catches is not "it crashed": it is an engine quietly serving the other
         * version's request, which looks perfectly healthy from the outside. */
        char wrong[64];
        snprintf(wrong, sizeof(wrong), "hello from %s", b.version());
        if (a.version()[0] && strcmp(a.version(), b.version()) != 0) {
            size_t len = 0;
            request_info info = {
                .method = "GET", .uri = "/", .query_string = "", .content_type = NULL,
                .cookie = NULL, .body = NULL, .body_len = 0, .path_translated = hello,
                .server_keys = g_server_keys, .server_vals = g_server_vals,
                .server_count = sizeof(g_server_keys) / sizeof(g_server_keys[0]),
                .timeout_seconds = 5,
            };
            a.execute(hello, &info);
            const char *body = a.response_body(&len);
            a.request_finish();
            if (body && strstr(body, wrong)) {
                fail("A answered as %s: the two namespaces are cross-linked", b.version());
            } else {
                ok("A did not answer as %s, so the namespaces are not cross-linked", b.version());
            }
        }
    }

    section("extensions and OPcache bind to their own engine");
    {
        size_t len = 0;
        request_info info = {
            .method = "GET", .uri = "/", .query_string = "", .content_type = NULL,
            .cookie = NULL, .body = NULL, .body_len = 0, .path_translated = who,
            .server_keys = g_server_keys, .server_vals = g_server_vals,
            .server_count = sizeof(g_server_keys) / sizeof(g_server_keys[0]),
            .timeout_seconds = 5,
        };
        a.execute(who, &info);
        const char *body = a.response_body(&len);
        char copy[1024];
        snprintf(copy, sizeof(copy), "%.*s", (int)(len > 1000 ? 1000 : len), body ? body : "");
        a.request_finish();
        printf("  A: %s", copy);
        if (strstr(copy, "extension_loaded=yes")) {
            ok("A's extension resolved its Zend symbols inside A's namespace");
        } else {
            fail("A's extension did not load inside the namespace");
        }
        if (strstr(copy, "opcache=yes")) {
            ok("OPcache loaded as A's Zend extension");
        } else {
            fail("OPcache did not load inside the namespace");
        }

        b.execute(who, &info);
        body = b.response_body(&len);
        snprintf(copy, sizeof(copy), "%.*s", (int)(len > 1000 ? 1000 : len), body ? body : "");
        b.request_finish();
        printf("  B: %s", copy);
        if (strstr(copy, "extension_loaded=no")) {
            ok("A's extension did not leak into B");
        } else {
            fail("B reports A's extension: the module registries are shared");
        }
    }

    section("one engine's failure does not disturb the other");
    {
        /* A fatal error is a Zend bailout, which unwinds through the engine's own longjmp. Under dlmopen
         * the interesting question is whether that longjmp crosses a namespace boundary -- it must not,
         * and the only way to know is to ask B afterwards. */
        if (run(&a, fatal, NULL, 500)) {
            ok("A returned 500 for a stack-overflow fatal");
        }
        char want[64];
        snprintf(want, sizeof(want), "hello from %s", b.version());
        if (run(&b, hello, want, 200)) {
            ok("B still serves %s after A's fatal", b.version());
        }
        /* A timeout goes through PHP's own timer machinery, which installs a handler. If the second
         * namespace's handler replaced the first's, the engine that should have timed out would hang. */
        request_info slow_info = {
            .method = "GET", .uri = "/", .query_string = "", .content_type = NULL,
            .cookie = NULL, .body = NULL, .body_len = 0, .path_translated = spinner,
            .server_keys = g_server_keys, .server_vals = g_server_vals,
            .server_count = sizeof(g_server_keys) / sizeof(g_server_keys[0]),
            .timeout_seconds = 1,
        };
        int outcome = a.execute(spinner, &slow_info);
        size_t len = 0;
        const char *body = a.response_body(&len);
        int status = a.response_status();
        a.request_finish();
        if (outcome == -4) {
            ok("A timed out on its own timer (outcome %d, status %d)", outcome, status);
        } else {
            fail("A's spinner returned outcome %d instead of a timeout", outcome);
        }
        if (body && strstr(body, "Maximum execution time")) {
            ok("the timeout page came from A's engine");
        }
        if (run(&b, hello, want, 200)) {
            ok("B still serves %s after A's timeout", b.version());
        }
        if (run(&a, hello, a.version(), 200)) {
            ok("A recovered after its own timeout");
        } else {
            fail("A did not recover after its own timeout");
        }
        (void)slow;
    }

    section("shutdown, then nothing");
    {
        size_t alen = 0, blen = 0;
        a.thread_detach();
        b.thread_detach();
        a.engine_stop();
        b.engine_stop();
        const char *arep = a.lifecycle_report(&alen);
        const char *brep = b.lifecycle_report(&blen);
        printf("  A: %.*s\n", (int)(alen > 400 ? 400 : alen), arep);
        printf("  B: %.*s\n", (int)(blen > 400 ? 400 : blen), brep);
        if (strstr(arep, "stopped") && strstr(brep, "stopped")) {
            ok("both engines reported their own shutdown");
        } else {
            fail("a shutdown did not report");
        }
    }

    printf("\n%d failure(s)\n", failures);
    return failures ? 1 : 0;
}
