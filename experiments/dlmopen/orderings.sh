#!/usr/bin/env bash
# Run each ordering in its own process, because a crash ends the process and the next ordering needs a clean
# one. The exit status says which ordering survived.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
mkdir -p "$WORK/scripts"
cd "$WORK" || exit 1

gcc -O1 -Wall -o orderings "$HERE/orderings.c" -ldl || exit 1

printf '<?php echo "served by ", PHP_VERSION, "\\n";\n' > scripts/hello.php

for order in start-stop load-load-start-b load-load-start-start load-start-load-start load-start-stop-load-start; do
    set +e
    echo
    stdbuf -o0 -e0 ./orderings ./shim-a.so ./shim-b.so ./scripts "$order" > "/tmp/order-$order.log" 2>&1
    rc=$?
    set -e
    sed 's/^/  /' "/tmp/order-$order.log"
    if [ "$rc" -eq 0 ]; then
        echo "  => exit 0"
    elif [ "$rc" -ge 128 ]; then
        echo "  => killed by signal $((rc - 128))"
    else
        echo "  => exit $rc"
    fi
done
