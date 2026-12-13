#!/usr/bin/env bash
# One place that knows where the two engines and their extensions live, so the experiment is reproducible
# rather than a set of remembered paths.
#
#   ./run.sh
#
# **No `pipefail` here.** Every diagnostic below is `producer | grep`, and this file is not an assertion:
# the experiment's own exit status is the result. Piping a 20,000-line symbol table into a `grep` that
# exits early is the same SIGPIPE trap that made `build-php-sdk.sh` report a present symbol as missing --
# see EXPERIMENT.md. `build-shim.sh` and `build-extension.sh` do assert, and they capture rather than pipe.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
SDK_A=${SDK_A:-$HOME/php-sdk-8.5.13/php}
SDK_B=${SDK_B:-$HOME/php-sdk-8.4.24/php}

mkdir -p "$WORK"
cd "$WORK"

echo "== engine A: $SDK_A"
grep -E 'define ZEND_MODULE_API_NO' "$SDK_A/include/Zend/zend_modules.h"
readelf -lW "$SDK_A/lib/libphp.so" | grep -i TLS | sed 's/^/   /'
echo "== engine B: $SDK_B"
grep -E 'define ZEND_MODULE_API_NO' "$SDK_B/include/Zend/zend_modules.h"
readelf -lW "$SDK_B/lib/libphp.so" | grep -i TLS | sed 's/^/   /'

echo
echo "== building the two shims"
bash "$HERE/build-shim.sh" "$SDK_A" "$WORK/shim-a.so"
bash "$HERE/build-shim.sh" "$SDK_B" "$WORK/shim-b.so"

echo
echo "== building one extension per engine"
bash "$HERE/build-extension.sh" "$SDK_A" "$WORK/ext-a"
bash "$HERE/build-extension.sh" "$SDK_B" "$WORK/ext-b"

echo
echo "== compiling the experiment"
gcc -O1 -Wall -o "$WORK/experiment" "$HERE/experiment.c" -ldl

mkdir -p "$WORK/scripts"
echo
echo "== running"
# `set +e` because a non-zero exit is the result under test, not a reason to stop before printing why.
set +e
"$WORK/experiment" "$WORK/shim-a.so" "$WORK/shim-b.so" "$WORK/scripts"
rc=$?
echo "exit=$rc"
exit $rc
