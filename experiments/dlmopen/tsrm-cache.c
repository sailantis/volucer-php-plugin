/*
 * Does namespace 2's engine read namespace 1's TSRM cache?
 *
 * `tsrm_get_ls_cache()` returns the calling thread's `_tsrm_ls_cache`, which is a `__thread` pointer the
 * engine sets during `tsrm_startup()`. Each namespace has its own copy of that variable, so after A starts,
 * A's returns A's cache and B's *should* still return NULL until B starts.
 *
 * If B's returns A's cache, the two namespaces are sharing the variable, and everything follows: B's
 * `SG()`/`EG()` macros would then resolve `sapi_globals_offset` (B's own number) inside A's cache block,
 * land somewhere unrelated, and produce exactly the `0x0c60` store the earlier trace showed.
 *
 * The value is compared by *address*, not by content, because two caches with equal contents would still be
 * a cross-link if they are the same allocation.
 *
 * Usage: ./tsrm-cache <shim-a.so> <shim-b.so> <script-dir>
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdio.h>

typedef void *(*ls_cache_fn)(void);
typedef size_t *(*offset_fn)(void);

/* `sapi_globals_offset` is a plain exported variable, so its address is the value's address. */
static size_t read_offset(void *handle, const char *name) {
    size_t *value = (size_t *)dlsym(handle, name);
    return value ? *value : (size_t)-1;
}

int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr, "usage: %s <shim-a.so> <shim-b.so> <script-dir>\n", argv[0]);
        return 2;
    }
    const char *dir = argv[3];

    void *a = dlmopen(LM_ID_NEWLM, argv[1], RTLD_NOW | RTLD_LOCAL);
    void *b = dlmopen(LM_ID_NEWLM, argv[2], RTLD_NOW | RTLD_LOCAL);
    if (!a || !b) {
        printf("dlmopen failed: %s\n", dlerror());
        return 1;
    }

    ls_cache_fn cache_a = (ls_cache_fn)dlsym(a, "tsrm_get_ls_cache");
    ls_cache_fn cache_b = (ls_cache_fn)dlsym(b, "tsrm_get_ls_cache");
    int (*start_a)(void) = (int (*)(void))dlsym(a, "vphp_engine_start");
    int (*set_ini_a)(const char *) = (int (*)(const char *))dlsym(a, "vphp_set_ini_entries");
    int (*attach_a)(void) = (int (*)(void))dlsym(a, "vphp_thread_attach");
    if (!cache_a || !cache_b || !start_a) {
        printf("bind failed: %s\n", dlerror());
        return 1;
    }

    printf("== before anything starts\n");
    printf("   A cache = %p, sapi_globals_offset = %zu\n", cache_a(), read_offset(a, "sapi_globals_offset"));
    printf("   B cache = %p, sapi_globals_offset = %zu\n", cache_b(), read_offset(b, "sapi_globals_offset"));
    fflush(stdout);

    char ini[256];
    snprintf(ini, sizeof(ini), "log_errors=1\ndisplay_startup_errors=0\nerror_log=%s/a.log\n", dir);
    set_ini_a(ini);
    printf("== starting A\n");
    fflush(stdout);
    if (start_a() != 0) {
        printf("   A failed to start\n");
        return 1;
    }
    attach_a();
    printf("   A started\n");
    void *a_cache = cache_a();
    void *b_cache = cache_b();
    printf("   A cache = %p\n", a_cache);
    printf("   B cache = %p%s\n", b_cache,
           b_cache == a_cache && a_cache != NULL ? "   <-- SAME AS A: the namespaces share the variable" : "");
    fflush(stdout);
    return 0;
}
