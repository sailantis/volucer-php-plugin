#!/usr/bin/env bash
# Build the C shim as a standalone shared object for one engine, so the dlmopen experiment can load it
# into a private link map.
#
# The shim lives inside `volucer-php-module` in the real crate, where `cc` compiles it into the Rust
# cdylib. Here it is a `.so` of its own, linked against that engine's `libphp.so` as NEEDED. That is the
# shape the experiment needs: `dlmopen(NEWLM, shim.so)` then pulls the *right* engine into that
# namespace as a dependency, without the loader ever consulting a search path that could pick the other
# version.
#
#   ./build-shim.sh <sdk-root> <output.so>
set -euo pipefail

SDK=${1:?usage: build-shim.sh <sdk-root> <output.so>}
OUT=${2:?usage: build-shim.sh <sdk-root> <output.so>}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)

INC="-I$SDK/include -I$SDK/include/main -I$SDK/include/Zend -I$SDK/include/TSRM -I$SDK/include/sapi"

# -fPIC because a shared object's text must be position independent even when the linker does not insist.
# The std pin and _GNU_SOURCE match the crate's build.rs for the reason given there: PHP's headers are
# C17 and use GNU string extensions.
gcc -O2 -g -shared -fPIC -std=gnu17 -D_GNU_SOURCE -DZTS=1 \
    $INC \
    -o "$OUT" \
    "$REPO/crates/volucer-php-ffi/shim/volucer_php.c" \
    -L"$SDK/lib" -lphp \
    -Wl,-rpath,"$SDK/lib"

echo "==> $OUT"
# `grep -c` rather than `grep -q`: it reads to end of input, so `nm` is never killed early, and the `|| true`
# covers the count being zero. Same trap as build-php-sdk.sh -- see EXPERIMENT.md.
printf '    exported vphp functions: %s\n' "$(nm -D --defined-only "$OUT" | grep -c ' T vphp_' || true)"
echo "--- NEEDED"
readelf -d "$OUT" | grep -E 'NEEDED|RUNPATH'
