/*
 * Does `glibc.rtld.optional_static_tls` actually do anything on this glibc?
 *
 * The earlier surplus test raised the tunable to 1 MiB and the two-engine crash did not change. That is
 * only meaningful if the tunable works, and a tunable that is silently ignored looks exactly like a
 * hypothesis that was wrong. This program is the control: a library whose TLS block is deliberately larger
 * than the default surplus, loaded into a namespace.
 *
 * The default surplus on x86-64 glibc 2.39 is 1664 bytes. With `-DTLS_BYTES=8192` the block cannot fit, so
 *   - with no tunable the load should be refused ("cannot allocate memory in static TLS block"), and
 *   - with the tunable raised it should succeed.
 *
 * If both runs behave the same, the tunable is not reaching the loader and the surplus hypothesis was never
 * tested -- which is a different conclusion from "the surplus is not the problem".
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdio.h>

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <big-tls.so>\n", argv[0]);
        return 2;
    }

    /* Report the tunable as the loader saw it, so "it was set" is a fact rather than an assumption. */
    const char *tunables = getenv("GLIBC_TUNABLES");
    printf("GLIBC_TUNABLES=%s\n", tunables ? tunables : "(unset)");

    void *handle = dlmopen(LM_ID_NEWLM, argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!handle) {
        printf("dlmopen FAILED: %s\n", dlerror());
        printf("=> the block did not fit; a raised tunable should change this\n");
        return 1;
    }
    Lmid_t id = -1;
    dlinfo(handle, RTLD_DI_LMID, &id);
    printf("dlmopen succeeded, link map %ld\n", (long)id);

    int (*set)(int) = (int (*)(int))dlsym(handle, "big_set");
    int (*get)(void) = (int (*)(void))dlsym(handle, "big_get");
    void *(*addr)(void) = (void *(*)(void))dlsym(handle, "big_address");
    if (!set || !get) {
        printf("dlsym failed: %s\n", dlerror());
        return 1;
    }
    set(4242);
    printf("wrote 4242, read back %d, block at %p\n", get(), addr ? addr() : NULL);
    return get() == 4242 ? 0 : 1;
}
