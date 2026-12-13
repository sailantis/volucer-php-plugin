#!/usr/bin/env bash
# Is the mismatched-extension failure deterministic, and does it depend on the rest of the file
# running concurrently? Every scenario exits 0 by hand, so this is a timing interaction.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1

for i in 1 2 3; do
    printf 'run %s: ' "$i"
    cargo test -p volucer-php-module --release --test diagnostics > "/tmp/diag-$i.log" 2>&1
    printf 'exit=%s ' "$?"
    grep -cE 'FAILED' "/tmp/diag-$i.log" | tr -d '\n'
    printf ' FAILED lines; '
    grep -E '^test result' "/tmp/diag-$i.log"
done

echo
echo "== and serialised, which removes the concurrency"
for i in 1 2; do
    printf 'serial run %s: ' "$i"
    cargo test -p volucer-php-module --release --test diagnostics -- --test-threads=1 > "/tmp/diags-$i.log" 2>&1
    printf 'exit=%s ' "$?"
    grep -E '^test result' "/tmp/diags-$i.log"
done
