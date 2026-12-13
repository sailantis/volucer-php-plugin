#!/usr/bin/env bash
# How much static TLS does this process have, and is the budget shared between namespaces?
#
# Each `dlmopen` of a library with an initial-exec block needs space from the loader's static TLS
# reservation. This measures how many copies fit, at a size below the default surplus and at sizes above it,
# which is the number that decides whether two PHP engines can be loaded into one process.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
cd "$WORK" || exit 1

gcc -O2 -g -shared -fPIC -ftls-model=initial-exec -DTLS_BYTES=1024 -o tls-small.so "$HERE/big-tls-lib.c" || exit 1
gcc -O2 -g -shared -fPIC -ftls-model=initial-exec -DTLS_BYTES=8192 -o tls-big.so "$HERE/big-tls-lib.c" || exit 1
gcc -O2 -g -shared -fPIC -ftls-model=initial-exec -DTLS_BYTES=16384 -o tls-bigger.so "$HERE/big-tls-lib.c" || exit 1
gcc -O2 -g -o tls-budget "$HERE/tls-budget.c" -ldl || exit 1

echo "== declared TLS block sizes"
for f in tls-small.so tls-big.so tls-bigger.so; do
    printf '   %-16s ' "$f"
    readelf -lW "$f" | awk '/TLS/ {print $6}'
done

try() {
    local label=$1 lib=$2 count=$3 surplus=$4
    echo
    echo "== $label"
    set +e
    if [ -n "$surplus" ]; then
        GLIBC_TUNABLES="glibc.rtld.optional_static_tls=$surplus" \
            stdbuf -o0 -e0 ./tls-budget "./$lib" "$count" 2>&1 | sed 's/^/   /'
    else
        stdbuf -o0 -e0 ./tls-budget "./$lib" "$count" 2>&1 | sed 's/^/   /'
    fi
    local rc=${PIPESTATUS[0]}
    if [ "$rc" -ge 128 ]; then
        echo "   => killed by signal $((rc - 128))"
    else
        echo "   => exit $rc"
    fi
    set -e
}

# 1 KiB blocks: how many fit in the default surplus?
try "1 KiB, no tunable, 8 loads (default surplus)"      tls-small.so 8 ""
try "1 KiB, no tunable, 2 loads"                        tls-small.so 2 ""

# 8 KiB blocks: refused without the tunable, so the tunable must be what admits them.
try "8 KiB, no tunable, 1 load"                         tls-big.so   1 ""
try "8 KiB, tunable 256 KiB, 1 load"                    tls-big.so   1 262144
try "8 KiB, tunable 256 KiB, 2 loads"                   tls-big.so   2 262144
try "8 KiB, tunable 256 KiB, 4 loads"                   tls-big.so   4 262144

# 16 KiB: does a bigger block just need a bigger reservation, or does the reservation cap the per-block size?
try "16 KiB, tunable 256 KiB, 1 load"                   tls-bigger.so 1 262144
try "16 KiB, tunable 1 MiB, 2 loads"                    tls-bigger.so 2 1048576
