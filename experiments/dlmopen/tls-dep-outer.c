/*
 * The subject of tls-dep-outer.c: nothing but a NEEDED entry on the library that owns the thread-local, and
 * forwarders, so the caller can reach it through this object the way the shim reaches the engine.
 *
 * Built with `-Wl,--no-as-needed` so the dependency is real rather than dropped by the linker.
 */
extern int probe_tls_set(int value);
extern int probe_tls_get(void);
extern void *probe_tls_address(void);

int outer_set(int value) { return probe_tls_set(value); }
int outer_get(void) { return probe_tls_get(); }
void *outer_address(void) { return probe_tls_address(); }
