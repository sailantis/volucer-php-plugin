#!/usr/bin/env bash
# Kill leftovers from a hung sabotage run, and confirm the shim was restored.
pkill -9 -f 'release/deps/engine-' 2>/dev/null
pkill -9 -f 'cargo test' 2>/dev/null
sleep 1
echo "leftover test binaries: $(pgrep -f 'release/deps/engine-' | wc -l | tr -d ' ')"
SHIM=$HOME/volucer-php-plugin/crates/volucer-php-ffi/shim/volucer_php.c
echo "shim: $(grep -c 'vphp_disarm_php_timer();' "$SHIM") disarm, $(grep -c 'zend_set_timeout(info->timeout_seconds' "$SHIM") sabotage"
if [ -f /tmp/volucer_php.c.orig ]; then
    if cmp -s /tmp/volucer_php.c.orig "$SHIM"; then
        echo "shim matches the pre-sabotage copy"
    else
        echo "shim DIFFERS from /tmp/volucer_php.c.orig -- restoring"
        cp /tmp/volucer_php.c.orig "$SHIM"
    fi
fi
