#!/usr/bin/env bash
# The diagnostics failure was intermittent and its assertion could not say which signal. Capture
# it: run the workspace repeatedly and keep the first failing log.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1

for i in $(seq 1 "$1"); do
    cargo test --workspace --release > "/tmp/loop-$i.log" 2>&1
    rc=$?
    if [ $rc -ne 0 ]; then
        echo "RUN $i FAILED (cargo exit=$rc) -- kept at /tmp/loop-$i.log"
        grep -nE 'signal|killed|FAILED|panicked|^failures:|^    [a-z_]+$' "/tmp/loop-$i.log" | head -20
        echo
        echo "--- the failing test's own output"
        sed -n '/^failures:$/,/^test result: FAILED/p' "/tmp/loop-$i.log" | head -60
        exit 1
    fi
    printf 'run %s ok\n' "$i"
done
echo "no failure in $1 runs"
