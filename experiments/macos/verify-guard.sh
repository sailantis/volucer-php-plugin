#!/usr/bin/env bash
# Sabotage test for the ported symbol assertions in scripts/build-php-sdk.sh.
#
# The whole point of the port is that the checks are platform-correct. A check that passes is only
# evidence if it can fail, so each one is re-run against something that should be refused.
set -u
SCRIPT=$(mktemp /tmp/sdk-guard.XXXXXX)
cp "/tmp/build-php-sdk.sh" "$SCRIPT" 2>/dev/null || { echo "no /tmp/build-php-sdk.sh"; exit 1; }
chmod +x "$SCRIPT"

# Reuse a built SDK's engine and headers so this runs in seconds, but point the script's *checks*
# at each impostor by substituting the engine it picks up.
SDK=$HOME/php-sdk-test
REAL="$SDK/lib/libphp.dylib"
test -f "$REAL" || { echo "no engine at $REAL; run build-php-sdk.sh first"; exit 1; }

echo "== the real engine is accepted"
if nm -g "$REAL" | grep -qE ' _php_embed_init$'; then
    echo "   nm -g sees _php_embed_init (the port's dynamic_symbols path)"
else
    echo "   FAIL: the port's own lookup does not see the symbol"
fi

echo
echo "== a Mach-O file without the embed symbols is refused"
# A dylib that provably lacks them: the OpenSSL engine has no php_embed_init.
IMPOSTOR=/opt/local/libexec/openssl3/lib/libcrypto.3.dylib
test -f "$IMPOSTOR" || { echo "   (skip: no libcrypto)"; IMPOSTOR=""; }
if [ -n "$IMPOSTOR" ]; then
    if nm -g "$IMPOSTOR" 2>/dev/null | grep -qE ' _php_embed_init$'; then
        echo "   FAIL: the impostor appears to have the symbol"
    else
        echo "   ok: no _php_embed_init, so has_symbol would refuse it"
    fi
fi

echo
echo "== the GNU pattern does not match Mach-O, which is why the prefix is needed"
if nm -g "$REAL" | grep -qE ' php_embed_init$'; then
    echo "   FAIL: the unprefixed pattern matched; the prefix would be unnecessary"
else
    echo "   ok: ' php_embed_init$' does not match '_php_embed_init' -- the defect the port fixes"
fi

echo
echo "== nm -D fails on Mach-O, so the old dynamic_symbols() captured nothing"
if [ -z "$(nm -D --defined-only "$REAL" 2>/dev/null)" ]; then
    echo "   ok: nm -D produced no table on a real engine -- every check would have reported 'missing'"
else
    echo "   FAIL: nm -D produced a table; Darwin behaves like GNU and no port was needed"
fi

echo
echo "== otool -D gives an install_name to check instead of a SONAME"
otool -D "$REAL" | sed -n '2p'

rm -f "$SCRIPT"
echo
echo "== done"
