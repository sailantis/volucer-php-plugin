#!/usr/bin/env bash
# Four discriminating runs, each isolating one variable.
#
# So far: one engine in one namespace works for both versions; a second namespace crashes inside
# `php_module_startup`; raising the static TLS surplus to 1 MiB does not help; a plain `__thread int` in two
# namespaces works. So the answer is not "the surplus ran out" and not "namespaces cannot do TLS".
#
# Each run below changes exactly one thing:
#
#   A A   the same engine twice -> if this works, the problem is about two *different* engines
#   B A   the order swapped     -> if this works, the problem is about the first namespace
#   A B   the original order    -> the control, so the comparison is against a known failure
#
# `LD_DEBUG=tls` is captured for the two-namespace case because the loader prints the offset it assigns,
# which is what turns "it crashed" into "it read offset X for engine A and offset Y for engine B".
set -uo pipefail
WORK=${WORK:-$HOME/dlmopen-probe}
cd "$WORK" || exit 1

run_pair() {
    local label=$1 first=$2 second=$3
    echo
    echo "== $label"
    set +e
    stdbuf -o0 -e0 ./experiment "./shim-$first.so" "./shim-$second.so" ./scripts > "/tmp/pair-$first$second.log" 2>&1
    local rc=$?
    set -e
    echo "   exit=$rc"
    grep -E '^(  ok|  FAIL|[0-9]+ failure)' "/tmp/pair-$first$second.log" | sed 's/^/   /'
    if grep -q 'Segmentation fault' "/tmp/pair-$first$second.log" 2>/dev/null; then
        echo "   (segfault)"
    fi
}

run_pair "A then A  (8.5.13, then 8.5.13 again)" a a
run_pair "B then A  (8.4.24 first, 8.5.13 second)" b a
run_pair "A then B  (the original order)" a b

echo
echo "== the loader's own account of the two namespaces"
set +e
LD_DEBUG=tls stdbuf -o0 -e0 ./experiment ./shim-a.so ./shim-b.so ./scripts 2>&1 \
    | grep -iE 'tls|namespace' | head -40 | sed 's/^/   /'
set -e
