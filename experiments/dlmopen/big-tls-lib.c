/* A thread-local block of the size given by TLS_BYTES, built by big-tls.sh with -DTLS_BYTES=8192. */
#ifndef TLS_BYTES
#  define TLS_BYTES 8192
#endif

static __thread char big_block[TLS_BYTES];

int big_set(int value) {
    big_block[0] = (char)value;
    return 0;
}

int big_get(void) { return (unsigned char)big_block[0]; }

void *big_address(void) { return big_block; }
