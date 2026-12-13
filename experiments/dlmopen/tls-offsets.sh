#!/usr/bin/env bash
# Show each namespace's TSRM cache pointer before any engine starts.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
cd "$WORK" || exit 1

gcc -O1 -Wall -o tls-offsets "$HERE/tls-offsets.c" -ldl || exit 1

echo "######## one namespace"
set +e
stdbuf -o0 -e0 ./tls-offsets ./shim-a.so
echo "   exit=$?"
echo
echo "######## two namespaces, the same engine"
stdbuf -o0 -e0 ./tls-offsets ./shim-a.so ./shim-a.so
echo "   exit=$?"
echo
echo "######## two namespaces, the two engines"
stdbuf -o0 -e0 ./tls-offsets ./shim-a.so ./shim-b.so
echo "   exit=$?"
set -e
