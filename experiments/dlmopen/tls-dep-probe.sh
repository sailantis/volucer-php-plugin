#!/usr/bin/env bash
# Does a *dependency's* initial-exec thread-local survive a second dlmopen namespace?
#
# This is the PHP arrangement: the caller names `outer`, and `outer` has a NEEDED entry on `inner`, which
# owns the `__thread`. The previous probe put the variable in the named object and passed, so if this one
# fails, the mechanism is "a dependency's static TLS in a second namespace", which is precisely `libphp.so`
# inside `dlmopen(NEWLM, shim.so)`.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}/tls-dep
mkdir -p "$WORK"
cd "$WORK" || exit 1

gcc -O2 -g -shared -fPIC -ftls-model=initial-exec -o inner.so "$HERE/tls-dep-lib.c" || exit 1
# Linked by path, not `-linner`: the file is `inner.so`, and `-l` would require the `libinner.so` spelling.
# `--no-as-needed` is what keeps the NEEDED entry, which is the whole arrangement under test.
gcc -O2 -g -shared -fPIC -o outer.so "$HERE/tls-dep-outer.c" \
    ./inner.so -Wl,--no-as-needed -Wl,-rpath,'$ORIGIN' || exit 1
gcc -O2 -g -o tls-dep-probe "$HERE/tls-dep-probe.c" -ldl || exit 1

echo "== the arrangement"
printf '   outer.so NEEDED: '; readelf -d outer.so | awk '/NEEDED/ {printf "%s ", $5} END {print ""}'
printf '   inner.so TLS:    '; readelf -lW inner.so | awk '/TLS/ {printf "filesz=0x%s\n", $6}'
echo "   inner.so access:"; objdump -d --no-show-raw-insn inner.so | awk '/<probe_tls_get>:/,/ret/' | sed 's/^/       /'

for count in 1 2 4; do
    echo
    echo "######## $count namespace(s)"
    set +e
    ./tls-dep-probe ./outer.so "$count"
    echo "   exit=$?"
    set -e
done
