#!/usr/bin/env bash
# Build the TLS-model probe and run it.
#
# The three builds are the same source with one flag changed. That is the entire experiment: if
# initial-exec is the model that breaks in a second namespace, the finding is about how PHP is compiled,
# and the `--enable-zts` build cannot be talked out of it by anything this repository does.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
mkdir -p "$WORK"
cd "$WORK" || exit 1

# global-dynamic is what -fPIC gives by default; naming it anyway keeps the three builds symmetric.
gcc -O2 -g -shared -fPIC -ftls-model=global-dynamic -o tls-gd.so "$HERE/tls-model-lib.c" || exit 1
gcc -O2 -g -shared -fPIC -ftls-model=initial-exec   -o tls-ie.so "$HERE/tls-model-lib.c" || exit 1
gcc -O2 -g -shared -fPIC -ftls-model=local-exec     -o tls-le.so "$HERE/tls-model-lib.c" 2>/tmp/le-warn.txt
le_built=$?
if [ "$le_built" -ne 0 ]; then
    echo "   local-exec could not be built as a shared object (expected; see below)"
    sed 's/^/   /' /tmp/le-warn.txt | head -3
fi

gcc -O2 -g -o tls-model-probe "$HERE/tls-model-probe.c" -ldl || exit 1

echo "== the TLS block each build declares"
for f in tls-gd.so tls-ie.so; do
    printf '   %-12s ' "$f"
    readelf -lW "$f" | awk '/TLS/ {printf "vaddr=0x%s filesz=0x%s\n", $3, $6}'
done

echo
echo "== the access sequence in each build, which is where the model shows up"
for f in tls-gd.so tls-ie.so; do
    echo "   --- $f"
    objdump -d --no-show-raw-insn "$f" | awk '/<probe_tls_get>:/,/ret/' | grep -E 'tls_get_addr|%fs:' | sed 's/^/       /'
done

echo
set +e
if [ "$le_built" -eq 0 ]; then
    ./tls-model-probe ./tls-gd.so ./tls-ie.so ./tls-le.so
else
    ./tls-model-probe ./tls-gd.so ./tls-ie.so
fi
echo "exit=$?"
