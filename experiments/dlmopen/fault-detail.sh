#!/usr/bin/env bash
# What exactly does the second engine touch when it dies?
#
# The earlier trace said `sapi_initialize_empty_request` at SAPI.c:559, faulting on a store through a
# pointer derived from `%fs:(-856)`. That is either a TLS offset that is wrong for this namespace, or a
# pointer that is right and points at something small. The two look identical in a backtrace and are
# completely different findings, so this run prints:
#
#   - the faulting instruction and the thread pointer (%fs base),
#   - whether the address that was dereferenced is mapped, and to what,
#   - the PHP source line, so the macro that produced the access can be read.
set -uo pipefail
WORK=${WORK:-$HOME/dlmopen-probe}
cd "$WORK" || exit 1
SRC=${SRC:-$HOME/php-8.4.24}

echo "== the source line the trace named"
set +e
sed -n '548,566p' "$SRC/main/SAPI.c" | nl -ba -v548 | sed 's/^/   /'
echo
echo "== how SG() reaches that memory in a ZTS build"
grep -n 'define SG(v)' -A3 "$SRC/main/SAPI.h" | sed 's/^/   /'
grep -n 'define SAPIG' -A3 "$SRC/main/SAPI.h" | sed 's/^/   /'
set -e

echo
echo "== gdb, with the fault's address resolved"
gdb -q -batch \
    -ex 'set confirm off' \
    -ex 'set pagination off' \
    -ex 'set print elements 0' \
    -ex 'handle SIGSEGV stop' \
    -ex 'run' \
    -ex 'echo \n--- fault\n' \
    -ex 'bt 3' \
    -ex 'echo \n--- instruction and thread pointer\n' \
    -ex 'x/4i $pc-8' \
    -ex 'p/x $fs_base' \
    -ex 'info registers rax rdx' \
    -ex 'echo \n--- is the bad address mapped?\n' \
    -ex 'info proc mappings' \
    --args ./orderings ./shim-a.so ./shim-b.so ./scripts load-start-load-start 2>&1 \
    | grep -vE '^\[Thread|^Using host|auto-load|^\(gdb\)' | head -60
