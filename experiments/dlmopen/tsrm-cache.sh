#!/usr/bin/env bash
# Is the second namespace reading the first namespace's TSRM cache?
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
mkdir -p "$WORK/scripts"
cd "$WORK" || exit 1

gcc -O1 -Wall -o tsrm-cache "$HERE/tsrm-cache.c" -ldl || exit 1
set +e
stdbuf -o0 -e0 ./tsrm-cache ./shim-a.so ./shim-b.so ./scripts
echo "exit=$?"
set -e
