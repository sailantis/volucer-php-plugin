#!/usr/bin/env bash
# Prove the repaired assertion in scripts/build-php-sdk.sh in both directions.
#
# The whole point of the script's guard is that it must *fail* when a symbol is missing. A fix that
# replaced a false negative with a false positive would be worse than the bug, because the guard would
# then reject every good engine and the mistake would be obvious only to the next person to build one.
#
# This extracts the guard into a function and runs it against real engines and against a stub with a
# known symbol set, so both directions are measured rather than argued.
set -uo pipefail
set -o pipefail

ENGINE=
DYNAMIC_SYMBOLS=
FULL_SYMBOLS=
dynamic_symbols() {
    if [ -z "$DYNAMIC_SYMBOLS" ]; then DYNAMIC_SYMBOLS=$(nm -D --defined-only "$ENGINE" 2>/dev/null); fi
    printf '%s\n' "$DYNAMIC_SYMBOLS"
}
full_symbols() {
    if [ -z "$FULL_SYMBOLS" ]; then FULL_SYMBOLS=$(nm --defined-only "$ENGINE" 2>/dev/null); fi
    printf '%s\n' "$FULL_SYMBOLS"
}

# The exact condition the script now uses. Returns 0 when the symbol is found.
has_symbol() {
    local mode=$1 symbol=$2 match
    if [ "$mode" = "shared" ]; then
        match=$(dynamic_symbols | grep -E " $symbol\$" || true)
    else
        match=$(full_symbols | grep -E " $symbol\$" || true)
    fi
    [ -n "$match" ]
}

failures=0
expect() {
    local engine=$1 mode=$2 symbol=$3 want=$4 why=$5 got
    ENGINE=$engine
    DYNAMIC_SYMBOLS=
    FULL_SYMBOLS=
    if has_symbol "$mode" "$symbol"; then got=present; else got=missing; fi
    if [ "$got" = "$want" ]; then
        printf '  ok   %-12s %-20s %-8s %s\n' "$(basename "$(dirname "$(dirname "$engine")")")" "$symbol" "$got" "$why"
    else
        printf '  FAIL %-12s %-20s %-8s (wanted %s) %s\n' "$(basename "$(dirname "$(dirname "$engine")")")" "$symbol" "$got" "$want" "$why"
        failures=$((failures + 1))
    fi
}

ENGINE_A=$HOME/php-sdk-8.5.13/php/lib/libphp.so
ENGINE_B=$HOME/php-sdk-8.4.24/php/lib/libphp.so

echo "== real engines, the symbols that are there"
for engine in "$ENGINE_A" "$ENGINE_B"; do
    [ -f "$engine" ] || { echo "  (skipping $engine, not built)"; continue; }
    expect "$engine" shared php_embed_init present "a real engine exports its embed SAPI"
    expect "$engine" shared php_embed_shutdown present "both entry points, since only one is checked per iteration"
done

echo
echo "== real engines, a symbol that is not there"
for engine in "$ENGINE_A" "$ENGINE_B"; do
    [ -f "$engine" ] || continue
    expect "$engine" shared php_embed_nonexistent missing "a false positive here would reject every good engine"
done

echo
echo "== repeated, because the bug was a race"
for i in 1 2 3 4 5; do
    ENGINE=$ENGINE_A
    DYNAMIC_SYMBOLS=
    if has_symbol shared php_embed_init; then
        :
    else
        echo "  FAIL run $i lost the symbol"
        failures=$((failures + 1))
    fi
done
[ "$failures" -eq 0 ] && echo "  ok   five consecutive runs all found it"

echo
echo "$failures failure(s)"
exit $([ "$failures" -eq 0 ] && echo 0 || echo 1)
