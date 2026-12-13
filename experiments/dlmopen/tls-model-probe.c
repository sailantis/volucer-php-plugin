/*
 * Does the TLS *model* decide whether a second dlmopen namespace works?
 *
 * Three libraries, identical source, built with global-dynamic (the compiler default for -fPIC),
 * initial-exec (what PHP uses), and local-exec (what a statically linked executable uses). Each is loaded
 * into its own namespace, twice, and each is asked to write and read its own thread-local.
 *
 * The point is not to find a model that "passes" but to identify the mechanism: if initial-exec is the one
 * that fails in the second namespace, then the crash in a second PHP engine is a property of how PHP is
 * compiled, and no arrangement of the shim can change it.
 *
 * Every module is asked for the *address* of its thread-local as well as its value, because a namespace
 * that was handed an offset already in use is visible there and nowhere else.
 *
 * Build: see tls-model-probe.sh. Run: ./tls-model-probe <gd.so> <ie.so>
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdio.h>

typedef int (*set_fn)(int);
typedef int (*get_fn)(void);
typedef void *(*addr_fn)(void);

static int failures;

/* Returns 1 when the module behaved, 0 when it did not. Never exits: one namespace failing must not stop
 * the probe from reporting the others. */
static int check(void *handle, const char *label, int value) {
    set_fn set = (set_fn)dlsym(handle, "probe_tls_set");
    get_fn get = (get_fn)dlsym(handle, "probe_tls_get");
    addr_fn addr = (addr_fn)dlsym(handle, "probe_tls_address");
    if (!set || !get || !addr) {
        printf("  FAIL %s: dlsym failed: %s\n", label, dlerror());
        failures++;
        return 0;
    }
    void *before = addr();
    set(value);
    int back = get();
    void *after = addr();
    if (back != value) {
        printf("  FAIL %s: wrote %d, read back %d (address %p -> %p)\n", label, value, back, before, after);
        failures++;
        return 0;
    }
    printf("  ok   %s: value %d, address %p\n", label, back, after);
    return 1;
}

static void *open_in_new_namespace(const char *path, const char *label) {
    void *handle = dlmopen(LM_ID_NEWLM, path, RTLD_NOW | RTLD_LOCAL);
    if (!handle) {
        printf("  FAIL %s: dlmopen failed: %s\n", label, dlerror());
        failures++;
        return NULL;
    }
    Lmid_t id = -1;
    dlinfo(handle, RTLD_DI_LMID, &id);
    printf("       %s is in link map %ld\n", label, (long)id);
    return handle;
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: %s <global-dynamic.so> <initial-exec.so> [local-exec.so]\n", argv[0]);
        return 2;
    }

    /* Stage 1: each model alone in the first namespace. If one model cannot work even once, that is a
     * property to know before the second namespace is blamed for anything. */
    for (int i = 1; i < argc && i <= 3; i++) {
        char label[64];
        snprintf(label, sizeof(label), "alone in namespace %d", i);
        printf("\n== %s (%s)\n", label, argv[i]);
        void *handle = open_in_new_namespace(argv[i], "module");
        if (handle) {
            check(handle, label, 100 + i);
        }
    }

    /* Stage 2: two namespaces, one module each. This is the shape that matters: the second namespace is
     * where a static TLS offset has to be found for a module that already has one in the first. */
    for (int i = 1; i < argc && i <= 3; i++) {
        printf("\n== two namespaces, both %s\n", argv[i]);
        void *first = open_in_new_namespace(argv[i], "first");
        void *second = open_in_new_namespace(argv[i], "second");
        if (first && second) {
            /* Different values, and the first is re-read afterwards: a namespace whose block aliases the
             * other's would answer 201 and then 203 for both. */
            check(first, "first", 201);
            check(second, "second", 202);
            check(first, "first again", 203);
        }
    }

    printf("\n%d failure(s)\n", failures);
    return failures ? 1 : 0;
}
