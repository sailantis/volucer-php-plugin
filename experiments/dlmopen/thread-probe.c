/*
 * Does a *fresh thread* fix the second namespace?
 *
 * The failure is a TLS read that lands on 0x0c60 instead of a pointer, and it happens only in the second
 * namespace that starts an engine. A static TLS block is allocated per thread, and for a namespace created
 * after the thread began running, glibc has to extend that thread's block out of the static surplus. The
 * suspicion is that the extension is not visible to code that was relocated to a fixed offset already.
 *
 * If that is what is happening, a thread created *after* both namespaces exist has a block that covers
 * both from the start, and the second engine can start. That is testable and it matters: it would turn "two
 * engines per process is impossible" into "two engines per process is possible if each engine owns a thread
 * created after the load", which is a workable shape for a server that already runs lanes.
 *
 * Each run is a separate process:
 *
 *   main        both engines started on the main thread        -- the known failure
 *   per-thread  each engine started on a thread of its own     -- the candidate
 *   same-thread engines started on the main thread, one after the other, for reference
 *
 * Usage: ./thread-probe <shim-a.so> <shim-b.so> <script-dir> <mode>
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <pthread.h>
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
    "GET", "/", "/tmp/x", "/", "HTTP/1.1", "thread-probe", "CGI/1.1", "/tmp", "127.0.0.1", "t.test",
};

typedef struct {
    void *handle;
    const char *label;
    const char *dir;
    int (*start)(void);
    void (*stop)(void);
    int (*set_ini)(const char *);
    int (*attach)(void);
    void (*detach)(void);
    int (*exec)(const char *, const request_info *);
    int (*finish)(void);
    const char *(*body)(size_t *);
    const char *(*last_error)(void);
} engine;

static void bind_engine(engine *e) {
    e->start = (int (*)(void))dlsym(e->handle, "vphp_engine_start");
    e->stop = (void (*)(void))dlsym(e->handle, "vphp_engine_stop");
    e->set_ini = (int (*)(const char *))dlsym(e->handle, "vphp_set_ini_entries");
    e->attach = (int (*)(void))dlsym(e->handle, "vphp_thread_attach");
    e->detach = (void (*)(void))dlsym(e->handle, "vphp_thread_detach");
    e->exec = (int (*)(const char *, const request_info *))dlsym(e->handle, "vphp_execute");
    e->finish = (int (*)(void))dlsym(e->handle, "vphp_request_finish");
    e->body = (const char *(*)(size_t *))dlsym(e->handle, "vphp_response_body");
    e->last_error = (const char *(*)(void))dlsym(e->handle, "vphp_last_error");
}

static int start_and_serve(engine *e) {
    char ini[512];
    snprintf(ini, sizeof(ini), "log_errors=1\ndisplay_startup_errors=0\nerror_log=%s/%s.log", e->dir, e->label);
    if (e->set_ini) e->set_ini(ini);
    printf("  %s: start...", e->label);
    fflush(stdout);
    int rc = e->start();
    if (rc != 0) {
        printf(" failed (%s)\n", e->last_error ? e->last_error() : "");
        return 0;
    }
    printf(" ok\n");
    fflush(stdout);
    if (e->attach) e->attach();

    char script[512];
    snprintf(script, sizeof(script), "%s/hello.php", e->dir);
    request_info info = {
        .method = "GET", .uri = "/", .query_string = "", .path_translated = script,
        .server_keys = keys, .server_vals = vals, .server_count = 10, .timeout_seconds = 5,
    };
    printf("  %s: request...", e->label);
    fflush(stdout);
    int outcome = e->exec(script, &info);
    size_t len = 0;
    const char *out = e->body(&len);
    printf(" outcome %d, %.*s\n", outcome, (int)(len > 80 ? 80 : len), out ? out : "");
    if (e->finish) e->finish();
    fflush(stdout);
    return 1;
}

static void stop_engine(engine *e) {
    printf("  %s: stop...", e->label);
    fflush(stdout);
    if (e->detach) e->detach();
    if (e->stop) e->stop();
    printf(" ok\n");
    fflush(stdout);
}

/* A thread that starts one engine and keeps it alive until the main thread says stop. */
typedef struct {
    engine *e;
    pthread_mutex_t *lock;
    pthread_cond_t *go;
    int *flag;
    int started;
} thread_job;

static void *thread_main(void *arg) {
    thread_job *job = (thread_job *)arg;
    job->started = start_and_serve(job->e);

    /* Park until the main thread has finished with the other engine, so both are alive at the same time --
     * that is the arrangement a server would actually run, and stopping one early would not test it. */
    pthread_mutex_lock(job->lock);
    while (*job->flag == 0) {
        pthread_cond_wait(job->go, job->lock);
    }
    pthread_mutex_unlock(job->lock);

    stop_engine(job->e);
    return NULL;
}

int main(int argc, char **argv) {
    if (argc < 5) {
        fprintf(stderr, "usage: %s <shim-a.so> <shim-b.so> <script-dir> <main|per-thread>\n", argv[0]);
        return 2;
    }
    const char *dir = argv[3], *mode = argv[4];

    engine a = {.label = "A", .dir = dir}, b = {.label = "B", .dir = dir};
    a.handle = dlmopen(LM_ID_NEWLM, argv[1], RTLD_NOW | RTLD_LOCAL);
    b.handle = dlmopen(LM_ID_NEWLM, argv[2], RTLD_NOW | RTLD_LOCAL);
    if (!a.handle || !b.handle) {
        printf("dlmopen failed: %s\n", dlerror());
        return 1;
    }
    bind_engine(&a);
    bind_engine(&b);
    printf("== mode %s\n", mode);

    if (strcmp(mode, "main") == 0) {
        if (!start_and_serve(&a)) return 1;
        if (!start_and_serve(&b)) return 1;
        stop_engine(&b);
        stop_engine(&a);
        printf("  both engines ran on the main thread\n");
        return 0;
    }

    if (strcmp(mode, "per-thread") == 0) {
        pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
        pthread_cond_t go = PTHREAD_COND_INITIALIZER;
        int flag = 0;
        thread_job job_a = {.e = &a, .lock = &lock, .go = &go, .flag = &flag};
        thread_job job_b = {.e = &b, .lock = &lock, .go = &go, .flag = &flag};

        pthread_t ta, tb;
        printf("  creating one thread per engine\n");
        fflush(stdout);
        pthread_create(&ta, NULL, thread_main, &job_a);
        pthread_create(&tb, NULL, thread_main, &job_b);
        pthread_join(ta, NULL);
        pthread_join(tb, NULL);

        /* Both threads have served; release them to stop. */
        pthread_mutex_lock(&lock);
        flag = 1;
        pthread_cond_broadcast(&go);
        pthread_mutex_unlock(&lock);

        printf("  per-thread run finished: A %s, B %s\n", job_a.started ? "started" : "FAILED",
               job_b.started ? "started" : "FAILED");
        return (job_a.started && job_b.started) ? 0 : 1;
    }

    fprintf(stderr, "unknown mode %s\n", mode);
    return 2;
}
