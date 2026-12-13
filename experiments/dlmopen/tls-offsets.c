/*
 * Read each namespace's own TSRM cache pointer, without starting an engine.
 *
 * The crash is a garbage read through the engine's `__thread` TSRM cache. Before concluding anything about
 * PHP, the offsets themselves can be seen: `tsrm_get_ls_cache()` is an ordinary exported function returning
 * the address of the calling thread's copy, so calling it from each namespace says whether the loader gave
 * the two namespaces distinct TLS blocks.
 *
 * Two facts decide the rest of the investigation:
 *
 *   - distinct, sane addresses -> the loader is fine and the crash is PHP reading something else;
 *   - equal, or one of them inside another allocation -> glibc handed the second namespace an offset already
 *     in use, and nothing in this repository can fix that.
 *
 * Build: see tls-offsets.sh.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdint.h>
#include <stdio.h>

typedef void *(*ls_cache_fn)(void);

/* The engine's own TLS symbol, if a build exports it. `_tsrm_ls_cache` is a `__thread` variable in a static
 * build and a hidden one in a shared build, so this is best effort and its absence is not a failure. */
static void report(void *handle, const char *label) {
    Lmid_t id = -1;
    dlinfo(handle, RTLD_DI_LMID, &id);
    printf("  %s: link map %ld\n", label, (long)id);

    ls_cache_fn get = (ls_cache_fn)dlsym(handle, "tsrm_get_ls_cache");
    if (!get) {
        printf("    tsrm_get_ls_cache: not exported (%s)\n", dlerror());
        return;
    }
    /* Called twice: a per-thread cache must be *stable*, and a value that changes between two calls in one
     * thread would mean the function is not reading a thread-local at all. */
    void *first = get();
    void *second = get();
    printf("    tsrm_get_ls_cache() = %p%s\n", first, first == second ? " (stable)" : " (UNSTABLE)");

    /* What lives at that address? The TSRM cache begins with the resource list pointer, so a plausible value
     * is either NULL or a heap address -- not something small like 0x0c60. */
    if (first) {
        uintptr_t head = *(const uintptr_t *)first;
        printf("    first word at that address: 0x%lx%s\n", (unsigned long)head,
               head != 0 && head < 0x10000 ? "  <-- not a pointer" : "");
    }
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <shim.so> [more.so ...]\n", argv[0]);
        return 2;
    }
    void *handles[8] = {0};
    int n = argc - 1 < 8 ? argc - 1 : 8;
    for (int i = 0; i < n; i++) {
        printf("\n== dlopen namespace %d: %s\n", i + 1, argv[i + 1]);
        handles[i] = dlmopen(LM_ID_NEWLM, argv[i + 1], RTLD_NOW | RTLD_LOCAL);
        if (!handles[i]) {
            printf("  dlmopen FAILED: %s\n", dlerror());
            continue;
        }
        char label[32];
        snprintf(label, sizeof(label), "namespace %d", i + 1);
        report(handles[i], label);
        fflush(stdout);
    }

    printf("\n== interleaved: every namespace's cache again\n");
    for (int i = 0; i < n; i++) {
        if (!handles[i]) continue;
        ls_cache_fn get = (ls_cache_fn)dlsym(handles[i], "tsrm_get_ls_cache");
        if (!get) continue;
        printf("  namespace %d: %p\n", i + 1, get());
        fflush(stdout);
    }
    return 0;
}
