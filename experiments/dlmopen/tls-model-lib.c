/*
 * The subject of tls-model-probe.c: three libraries that differ *only* in TLS model.
 *
 * The earlier probe used an ordinary `__thread int`, which `-fPIC` compiles in the global-dynamic model:
 * every access goes through `__tls_get_addr()`, and glibc's implementation of that call is namespace aware
 * because it looks the module up by the `(module, offset)` pair baked into the caller's GOT.
 *
 * PHP is not compiled that way. `ZEND_TSRMLS_CACHE` and the Zend globals are `-ftls-model=initial-exec`
 * (PHP's build system passes it), and initial-exec is resolved by the loader at load time to a fixed offset
 * from the thread pointer. That is the model where a second namespace is the interesting case, because the
 * loader must give the second namespace's copy a *different* offset, and glibc's static TLS surplus is a
 * fixed reservation.
 *
 * Build this file three times with different `-ftls-model` values (see tls-model-probe.sh), which is the only
 * difference between them.
 */
static __thread int probe_value;
/* A second variable, so the block is not trivially small: an engine's TLS is hundreds of bytes. */
static __thread char probe_padding[256];

int probe_tls_set(int value) {
    probe_value = value;
    probe_padding[0] = (char)(value & 0x7f);
    return 0;
}

int probe_tls_get(void) { return probe_value; }

/* Reading the address of a TLS variable from outside is what makes the *offset* observable: two namespaces
 * that were assigned the same static offset would report pointers at the same distance from the thread
 * pointer, which is the failure this probe exists to make visible. */
void *probe_tls_address(void) { return &probe_value; }
