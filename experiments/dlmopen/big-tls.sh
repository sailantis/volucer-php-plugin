#!/usr/bin/env bash
# Is glibc.rtld.optional_static_tls reaching the loader at all?
#
# This is the control for the surplus hypothesis. Without it, "raising the tunable did not help" is
# indistinguishable from "the tunable was ignored", and the two support opposite conclusions.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
cd "$WORK" || exit 1

gcc -O2 -g -shared -fPIC -ftls-model=initial-exec -DTLS_BYTES=8192 -o big-tls.so "$HERE/big-tls-lib.c" || exit 1
gcc -O2 -g -o big-tls-probe "$HERE/big-tls-probe.c" -ldl || exit 1

echo "== the block this library declares"
readelf -lW big-tls.so | awk '/TLS/ {printf "   filesz=0x%s (%d bytes)\n", $6, strtonum("0x" $6)}'

run() {
    local label=$1 surplus=$2
    echo
    echo "== $label"
    set +e
    if [ -n "$surplus" ]; then
        GLIBC_TUNABLES="glibc.rtld.optional_static_tls=$surplus" stdbuf -o0 -e0 ./big-tls-probe ./big-tls.so
    else
        stdbuf -o0 -e0 ./big-tls-probe ./big-tls.so
    fi
    echo "   exit=$?"
    set -e
}

run "no tunable (the default surplus should be too small)" ""
run "glibc.rtld.optional_static_tls=65536"                65536
run "glibc.rtld.optional_static_tls=1048576"              1048576
