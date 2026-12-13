#!/usr/bin/env bash
# Does starting an engine in one namespace break static TLS in another?
#
# Two runs of the same program, differing only in whether the engine is started. That is the whole test:
# if namespace 2's TLS works in the control and fails after a start, the fault is platform-level.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
mkdir -p "$WORK/scripts"
cd "$WORK" || exit 1

gcc -O2 -g -shared -fPIC -ftls-model=initial-exec -DTLS_BYTES=512 -o tls-512.so "$HERE/big-tls-lib.c" || exit 1
gcc -O1 -Wall -o tls-after-engine "$HERE/tls-after-engine.c" -ldl || exit 1
printf '<?php echo "served by ", PHP_VERSION;\n' > scripts/hello.php

for mode in --no-start --start; do
    set +e
    echo
    stdbuf -o0 -e0 ./tls-after-engine ./shim-a.so ./tls-512.so ./scripts "$mode"
    rc=$?
    set -e
    if [ "$rc" -ge 128 ]; then
        echo "  => killed by signal $((rc - 128))"
    else
        echo "  => exit $rc"
    fi
done
