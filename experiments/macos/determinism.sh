#!/usr/bin/env bash
# With MallocScribble on macOS, is the restart failure now deterministic every run?
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1

for i in 1 2 3 4; do
    cargo test -p volucer-php-module --release --test diagnostics --test restart > "/tmp/dd-$i.log" 2>&1
    rc=$?
    pass=$(grep -c '^test result: ok' "/tmp/dd-$i.log")
    fail=$(grep -c '^test result: FAILED' "/tmp/dd-$i.log")
    printf 'run %s: exit=%s ok-binaries=%s failed-binaries=%s\n' "$i" "$rc" "$pass" "$fail"
done

echo
echo "=== the failure messages (one run's worth)"
grep -hE 'killed by signal|Possible integer overflow|exited with' /tmp/dd-1.log | head -6
