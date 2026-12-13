#!/usr/bin/env bash
# The restart scenario segfaults intermittently on macOS, after round 1 and before round 2.
# Get the frame where it happens.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1

# Confirm the shim under test is the fixed one, not a leftover sabotage.
echo "shim: $(grep -c 'vphp_deadline_release_all();' crates/volucer-php-ffi/shim/volucer_php.c) release_all, $(grep -c 'zend_set_timeout(info->timeout_seconds' crates/volucer-php-ffi/shim/volucer_php.c) sabotage"

BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

for attempt in 1 2 3 4 5; do
    echo "== attempt $attempt"
    out=$(VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
        lldb -b -o 'settings set target.env-vars VOLUCER_RESTART_SCENARIO=restart' \
             -o "settings set target.env-vars VOLUCER_RESTART_MODULE=$MOD" \
             -o run -o 'thread backtrace -c 25' -o quit -- \
             "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1)
    if echo "$out" | grep -q 'stop reason = EXC_BAD_ACCESS'; then
        echo "$out" | sed -n '/stop reason = EXC_BAD_ACCESS/,/^$/p' | head -40
        echo "--- caught it"
        break
    fi
    echo "   (round 1 and 2 both completed this time)"
done
