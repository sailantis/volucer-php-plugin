#!/usr/bin/env bash
# How is ZEND_TLS defined on Darwin? If it is not __thread, then every ZEND_TLS variable in the
# shim -- the shim has many, predating my change -- lives in a single shared instance, which would
# explain a cross-thread crash. Check the actual definition rather than assuming.
SDK=${1:-$HOME/php-sdk-test}
echo "== ZEND_TLS"
grep -rn 'define ZEND_TLS' "$SDK/include/" 2>/dev/null

echo
echo "== the TLS section of zend_portability / zend.h"
grep -rn -B3 -A12 'define ZEND_TLS' "$SDK/include/Zend/zend_portability.h" 2>/dev/null \
    || grep -rn -B3 -A12 'define ZEND_TLS' "$SDK/include/Zend/"*.h 2>/dev/null | head -40

echo
echo "== ZTS and HAVE_TLS in php_config.h"
grep -nE 'ZTS 1|HAVE_TLS|#undef ZTS' "$SDK/include/main/php_config.h"

echo
echo "== what the shim's object actually emits for a ZEND_TLS variable"
obj=$(ls ~/volucer-php-plugin/target/release/build/volucer-php-ffi-*/out/*volucer_php.o 2>/dev/null | head -1)
if [ -n "$obj" ]; then
    nm "$obj" | grep -E 'g_deadline_slot|g_output$|g_attached' | head
    echo "--- thread-local sections?"
    otool -l "$obj" | grep -A3 -E 'sectname __thread_bss|sectname __thread_data|sectname __data$' | head -20
fi
