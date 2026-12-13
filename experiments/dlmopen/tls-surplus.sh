#!/usr/bin/env bash
# Is the second namespace's failure glibc's static TLS surplus, and does raising the surplus fix it?
#
# glibc reserves a fixed block of static TLS beyond what the main program and its initial dependencies
# need, so that a library loaded later with the initial-exec model can still be placed. That reservation is
# finite (`TLS_STATIC_SURPLUS`), and each `dlmopen` namespace needs its own copy for the library loaded into
# it. When it runs out, the loader is supposed to refuse the load with "cannot allocate memory in static TLS
# block".
#
# A PHP engine needs roughly the whole surplus on its own: ZEND_TSRMLS_CACHE and the Zend globals are
# initial-exec. So if one engine fits and two do not, the tunable is the test: set it high and the second
# engine either starts or does not.
#
# `glibc.rtld.optional_static_tls` takes a size in bytes, and the default is 1664 on x86-64 glibc 2.39.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
cd "$WORK" || exit 1

echo "== glibc"
ldd --version | head -1

echo
echo "== the default, as the experiment already showed"
set +e
stdbuf -o0 -e0 ./experiment ./shim-a.so ./shim-b.so ./scripts > /tmp/dlmopen-default.log 2>&1
echo "   exit=$? (139 is the SIGSEGV the second engine's TLS read produces)"
sed -n '1,12p' /tmp/dlmopen-default.log | sed 's/^/   /'

for surplus in 65536 262144 1048576; do
    echo
    echo "== glibc.rtld.optional_static_tls=$surplus"
    set +e
    GLIBC_TUNABLES="glibc.rtld.optional_static_tls=$surplus" \
        stdbuf -o0 -e0 ./experiment ./shim-a.so ./shim-b.so ./scripts > "/tmp/dlmopen-$surplus.log" 2>&1
    rc=$?
    echo "   exit=$rc"
    # The interesting lines only: a passing run says so, and a failing one says where.
    grep -E '^(==|  ok|  FAIL|[0-9]+ failure)' "/tmp/dlmopen-$surplus.log" | sed 's/^/   /'
done
