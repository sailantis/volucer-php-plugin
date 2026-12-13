/*
 * Is glibc's static TLS surplus per process or per namespace?
 *
 * This is the question the earlier big-TLS test raised and did not answer. With a block larger than the
 * surplus, `dlmopen` refused the load ("cannot allocate memory in static TLS block") -- so the surplus is
 * checked. With the tunable raised, the load *succeeded and then segfaulted* on the first access. Those two
 * facts together are the signature of a block that was carved out of a reservation already spent: the load
 * succeeded because the total was large enough, and the access faulted because the address it was given is
 * not inside the thread's static area.
 *
 * The test is a sequence of loads in one process, at two sizes:
 *
 *   small (1 KiB)  -- fits inside the default 1664-byte surplus; N of them say how many copies are allowed
 *   big   (8 KiB)  -- larger than the default surplus, so a load can only be satisfied by the tunable
 *
 * If *one* big load succeeds with the tunable raised and a *second* crashes, the reservation is
 * process-wide and finite. That is the finding that decides whether two PHP engines can coexist: PHP's own
 * TLS is close to the whole default surplus, so a second engine would be the second big load.
 *
 * Build and run: tls-budget.sh.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdio.h>
#include <stdlib.h>

typedef int (*set_fn)(int);
typedef int (*get_fn)(void);

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: %s <library.so> <count>\n", argv[0]);
        return 2;
    }
    const char *path = argv[1];
    int count = atoi(argv[2]);
    const char *tunables = getenv("GLIBC_TUNABLES");
    printf("GLIBC_TUNABLES=%s, %d load(s) of %s\n", tunables ? tunables : "(unset)", count, path);

    for (int i = 0; i < count; i++) {
        printf("  load %d: dlmopen...", i + 1);
        fflush(stdout);
        void *handle = dlmopen(LM_ID_NEWLM, path, RTLD_NOW | RTLD_LOCAL);
        if (!handle) {
            printf(" REFUSED (%s)\n", dlerror());
            return 1;
        }
        Lmid_t id = -1;
        dlinfo(handle, RTLD_DI_LMID, &id);
        set_fn set = (set_fn)dlsym(handle, "big_set");
        get_fn get = (get_fn)dlsym(handle, "big_get");
        if (!set || !get) {
            printf(" loaded but dlsym failed: %s\n", dlerror());
            return 1;
        }
        printf(" ok in map %ld, accessing...", (long)id);
        fflush(stdout);
        set(10 + i);
        int back = get();
        printf(" read %d%s\n", back, back == 10 + i ? "" : "  <-- WRONG");
        fflush(stdout);
        if (back != 10 + i) {
            return 1;
        }
    }
    printf("all %d loads worked\n", count);
    return 0;
}
