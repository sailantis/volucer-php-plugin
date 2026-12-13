#!/usr/bin/env bash
# Does giving each engine its own thread let both start?
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
mkdir -p "$WORK/scripts"
cd "$WORK" || exit 1

gcc -O1 -Wall -o thread-probe "$HERE/thread-probe.c" -ldl -lpthread || exit 1
printf '<?php echo "served by ", PHP_VERSION;\n' > scripts/hello.php

for mode in main per-thread; do
    set +e
    echo
    stdbuf -o0 -e0 ./thread-probe ./shim-a.so ./shim-b.so ./scripts "$mode"
    rc=$?
    set -e
    if [ "$rc" -ge 128 ]; then
        echo "  => killed by signal $((rc - 128))"
    else
        echo "  => exit $rc"
    fi
done
