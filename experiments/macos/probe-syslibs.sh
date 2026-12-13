#!/usr/bin/env bash
# Do the explicit system libraries matter when linking against a *shared* engine on macOS?
#
# On Linux `-lphp -lssl -lcrypto ...` works because Debian puts those in /usr/lib. On macOS with
# MacPorts they are in /opt/local/{lib,libexec/openssl3/lib}, which ld64 does not search — so the
# question is whether they are needed at all, or whether the engine's own load commands already
# name them.
set -u
PATH="/opt/local/bin:$PATH"
SDK=$HOME/php-sdk-test
W=$(mktemp -d)
cd "$W" || exit 1

cat > t.c <<'EOF'
#include <php.h>
#include <sapi/embed/php_embed.h>
int use_engine(void) { return (int)sizeof(zend_string); }
EOF

echo "== 1. compile the shim object"
clang -std=gnu17 -D_GNU_SOURCE -DZTS=1 \
    -I"$SDK/include" -I"$SDK/include/main" -I"$SDK/include/Zend" \
    -I"$SDK/include/TSRM" -I"$SDK/include/sapi" \
    -c t.c -o t.o && echo "   ok"

echo
echo "== 2. link with -lphp ONLY (no -lssl/-lcrypto/-lonig)"
if clang -dynamiclib -o t-only.dylib t.o -L"$SDK/lib" -lphp 2>&1; then
    echo "   LINKED"
else
    echo "   FAILED"
fi

echo
echo "== 3. what did it record as its dependency?"
otool -L t-only.dylib 2>/dev/null | tail -n +2 | head -5

echo
echo "== 4. and does the executable form also link with -lphp only?"
if clang -o t-exe t.o -L"$SDK/lib" -lphp -Wl,-export_dynamic 2>&1; then
    echo "   LINKED"
else
    echo "   FAILED"
fi

echo
echo "== 5. is anything from ssl/crypto/onig actually undefined in the object?"
nm -u t.o 2>/dev/null | head -5

cd /
rm -rf "$W"
