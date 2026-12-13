#!/usr/bin/env bash
# The repaired symbol assertion, extracted and run against the two real engines.
#
# `verify-guard.sh` proves the logic in isolation; this runs the exact lines from
# `scripts/build-php-sdk.sh` against real artifacts, because the bug it fixes was only visible on a real
# symbol table. A guard that passes a stub and fails an engine is the shape of the original defect.
set -uo pipefail
set -o pipefail

check_one() {
    local engine=$1 mode=$2
    local DYNAMIC_SYMBOLS=
    local FULL_SYMBOLS=
    dynamic_symbols() {
        if [ -z "$DYNAMIC_SYMBOLS" ]; then DYNAMIC_SYMBOLS=$(nm -D --defined-only "$engine" 2>/dev/null); fi
        printf '%s\n' "$DYNAMIC_SYMBOLS"
    }
    full_symbols() {
        if [ -z "$FULL_SYMBOLS" ]; then FULL_SYMBOLS=$(nm --defined-only "$engine" 2>/dev/null); fi
        printf '%s\n' "$FULL_SYMBOLS"
    }

    printf '== %s (%s)\n' "$engine" "$mode"
    for symbol in php_embed_init php_embed_shutdown; do
        local match
        if [ "$mode" = shared ]; then
            match=$(dynamic_symbols | grep -E " $symbol\$" || true)
        else
            match=$(full_symbols | grep -E " $symbol\$" || true)
        fi
        if [ -z "$match" ]; then
            echo "   MISSING $symbol  <-- would have failed the build"
            return 1
        fi
        echo "   found   $symbol"
    done

    # And a symbol that is genuinely absent, so this is not a check that always says yes.
    local absent
    if [ "$mode" = shared ]; then
        absent=$(dynamic_symbols | grep -E ' php_embed_definitely_not_here$' || true)
    else
        absent=$(full_symbols | grep -E ' php_embed_definitely_not_here$' || true)
    fi
    if [ -n "$absent" ]; then
        echo "   FALSE POSITIVE: reported an absent symbol as present"
        return 1
    fi
    echo "   correctly silent about an absent symbol"
    return 0
}

failures=0
check_one "$HOME/php-sdk-8.5.13/php/lib/libphp.so" shared || failures=$((failures + 1))
check_one "$HOME/php-sdk-8.4.24/php/lib/libphp.so" shared || failures=$((failures + 1))
if [ -f "$HOME/php-sdk-static-8.5.13/php/lib/libphp.a" ]; then
    check_one "$HOME/php-sdk-static-8.5.13/php/lib/libphp.a" static || failures=$((failures + 1))
fi

echo
echo "$failures failure(s)"
exit $([ "$failures" -eq 0 ] && echo 0 || echo 1)
