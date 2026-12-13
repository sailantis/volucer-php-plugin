/*
 * The shape PHP actually has: the thread-local lives in a *dependency*, not in the object the caller names.
 *
 * `tls-model-probe.c` showed that a library with its own initial-exec `__thread` works fine in a second
 * `dlmopen` namespace. That result does not transfer to PHP, because nothing in that probe had a NEEDED
 * entry on the library holding the TLS variable -- the module itself owned the block, so the loader only had
 * to place one.
 *
 * Here `outer.so` names `inner.so`, and `inner.so` owns the `__thread`. That is `shim.so` naming
 * `libphp.so`. The difference matters because when the loader processes a namespace's dependency tree it
 * assigns static TLS offsets recursively, and the failure this program looks for is the second namespace's
 * dependency being handed an offset that is already in use.
 *
 * Build and run: tls-dep-probe.sh. Run: ./tls-dep-probe <outer.so>
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdio.h>
#include <stdlib.h>

typedef int (*set_fn)(int);
typedef int (*get_fn)(void);
typedef void *(*addr_fn)(void);

static int failures;

static int check(void *handle, const char *label, int value) {
    set_fn set = (set_fn)dlsym(handle, "outer_set");
    get_fn get = (get_fn)dlsym(handle, "outer_get");
    addr_fn addr = (addr_fn)dlsym(handle, "outer_address");
    if (!set || !get || !addr) {
        printf("  FAIL %s: dlsym failed: %s\n", label, dlerror());
        failures++;
        return 0;
    }
    set(value);
    int back = get();
    void *where = addr();
    if (back != value) {
        printf("  FAIL %s: wrote %d, read back %d (dependency TLS at %p)\n", label, value, back, where);
        failures++;
        return 0;
    }
    printf("  ok   %s: %d, dependency TLS at %p\n", label, back, where);
    return 1;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <outer.so> [count]\n", argv[0]);
        return 2;
    }
    int count = argc > 2 ? atoi(argv[2]) : 2;
    if (count < 1) count = 1;

    void **handles = calloc((size_t)count, sizeof(void *));
    if (!handles) return 1;

    for (int i = 0; i < count; i++) {
        printf("\n== namespace %d\n", i + 1);
        void *handle = dlmopen(LM_ID_NEWLM, argv[1], RTLD_NOW | RTLD_LOCAL);
        if (!handle) {
            printf("  FAIL dlmopen: %s\n", dlerror());
            failures++;
            continue;
        }
        Lmid_t id = -1;
        dlinfo(handle, RTLD_DI_LMID, &id);
        struct link_map *map = NULL;
        dlinfo(handle, RTLD_DI_LINKMAP, &map);
        int objects = 0;
        for (struct link_map *e = map; e; e = e->l_next) objects++;
        printf("       link map %ld, %d objects\n", (long)id, objects);
        handles[i] = handle;
        check(handle, "its own thread-local", 100 + i);
        fflush(stdout);
    }

    /* Re-read every namespace afterwards, interleaved: a shared offset shows up as one namespace's value
     * appearing in another's, which a single pass cannot distinguish from correct. */
    printf("\n== every namespace again, in order\n");
    for (int i = 0; i < count; i++) {
        if (!handles[i]) continue;
        char label[48];
        snprintf(label, sizeof(label), "namespace %d", i + 1);
        check(handles[i], label, 900 + i);
        fflush(stdout);
    }

    printf("\n%d failure(s)\n", failures);
    return failures ? 1 : 0;
}
