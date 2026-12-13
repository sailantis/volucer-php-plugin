#!/usr/bin/env bash
# Measure what a one-second per-request deadline actually becomes on this platform while another
# thread serves ordinary requests that arm their own deadline.
SDK=${SDK:-$HOME/php-sdk-test}
SRC=$(dirname "$0")/repro-zts-timeout.c
[ -f "$SRC" ] || SRC=$HOME/volucer-php-plugin/experiments/macos/repro-zts-timeout.c

cc -O1 -o /tmp/repro "$SRC" \
    -I"$SDK/include" -I"$SDK/include/main" -I"$SDK/include/Zend" \
    -I"$SDK/include/TSRM" -I"$SDK/include/sapi" -DZTS=1 \
    -L"$SDK/lib" -lphp -Wl,-rpath,"$SDK/lib" -lpthread || exit 1

for i in 1 2 3; do
    echo "== run $i"
    /tmp/repro 2>&1 | grep -E 'engine:|A: |B: |RESULT'
done
