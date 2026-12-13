#!/usr/bin/env bash
# Build the probe extension once per engine, because a PHP extension is tied to one engine's module API.
#
# The two builds are deliberately written to different file names: `extension=volucer_probe` resolves to
# `volucer_probe.so` in the engine's `extension_dir`, so giving each engine its own directory is what
# makes "A loaded the extension and B did not" a real statement rather than a shared accident.
#
#   ./build-extension.sh <sdk-root> <extension-dir>
set -euo pipefail

SDK=${1:?usage: build-extension.sh <sdk-root> <extension-dir>}
DEST=${2:?usage: build-extension.sh <sdk-root> <extension-dir>}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
SOURCE=$REPO/crates/volucer-php-module/tests/fixtures/volucer_probe.c

mkdir -p "$DEST"
gcc -O2 -g -shared -fPIC -std=gnu17 -D_GNU_SOURCE -DZTS=1 -DCOMPILE_DL_VOLUCER_PROBE=1 \
    -I"$SDK/include" -I"$SDK/include/main" -I"$SDK/include/Zend" -I"$SDK/include/TSRM" \
    -I"$SDK/include/sapi" \
    -o "$DEST/volucer_probe.so" \
    "$SOURCE"

echo "==> $DEST/volucer_probe.so"
readelf -d "$DEST/volucer_probe.so" | grep -E 'NEEDED|RUNPATH' || echo "(no NEEDED entries)"
