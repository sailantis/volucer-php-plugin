/*
 * The subject of tls-dep-lib.c: a library with one initial-exec thread-local.
 *
 * This is the PHP case exactly: an engine whose globals are `-ftls-model=initial-exec`, loaded as a
 * *dependency* of something else, rather than the library the caller names.
 */
static __thread int probe_value;
static __thread char probe_padding[512];

/* `noinline` and separately compiled so the access cannot be folded into the caller: the point is that the
 * access happens inside the library that owns the variable, as Zend's own macros do. */
__attribute__((noinline)) int probe_tls_set(int value) {
    probe_value = value;
    probe_padding[value & 0x1ff] = (char)value;
    return 0;
}

__attribute__((noinline)) int probe_tls_get(void) { return probe_value; }

__attribute__((noinline)) void *probe_tls_address(void) { return &probe_value; }
