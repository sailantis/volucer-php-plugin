#!/usr/bin/env bash
# Diff sapi_module_struct between the two engines, and show the shim's positional initializer beside it.
#
# A positional initializer that is one field short is not a style problem: every callback after the gap
# shifts by one pointer, so the engine calls a function of the wrong signature. The symptom is a segfault
# with no message -- the shape of failure that gets blamed on dlmopen and is actually a C bug that a
# single-version build would never expose, because against one engine the initializer either matches or
# does not compile.
set -uo pipefail
A=$HOME/php-sdk-8.4.24/php/include/main/SAPI.h
B=$HOME/php-sdk-8.5.13/php/include/main/SAPI.h

dump() {
    awk '/^struct _sapi_module_struct \{/,/^};/' "$1"
}

echo "== 8.4.24 vs 8.5.13"
dump "$A" > /tmp/sapi84.txt
dump "$B" > /tmp/sapi85.txt
if diff -u /tmp/sapi84.txt /tmp/sapi85.txt > /tmp/sapi-diff.txt; then
    echo "   identical"
else
    cat /tmp/sapi-diff.txt
fi

echo
echo "== the shim's initializer, one entry per line"
awk '/static sapi_module_struct g_sapi_module = \{/,/^\};/' \
    /mnt/e/Sailantis/volucer-php-plugin/crates/volucer-php-ffi/shim/volucer_php.c \
    | nl
