#!/usr/bin/env bash
# Was the macOS restart segfault pre-existing, or introduced by the deadline monitor?
#
# Build the shim from before the change (HEAD~1, which uses PHP's own zend_set_timeout) and run the
# SAME restart scenario with MallocScribble. The scenario is the strengthened one, so it arms a
# deadline in round 1 just as it does with the new code.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

cp "$SHIM" /tmp/vphp.current
trap 'cp /tmp/vphp.current "$SHIM"; touch "$SHIM"' EXIT

echo "== current shim (deadline monitor)"
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
    | grep -vE '^running|^test |^$|^test result'

echo
echo "== shim from HEAD~1 (PHP's own zend_set_timeout, no monitor)"
cp /tmp/shim_old.c "$SHIM"
if ! grep -q 'zend_set_timeout(info->timeout_seconds' "$SHIM"; then
    echo "   HEAD~1 shim not in place -- copy /tmp/shim_old.c first"
    exit 1
fi
touch "$SHIM"
cargo build --tests --release > /tmp/old-build.log 2>&1 || { echo "BUILD FAILED"; tail -15 /tmp/old-build.log; exit 1; }
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
    | grep -vE '^running|^test |^$|^test result'

cp /tmp/vphp.current "$SHIM"; touch "$SHIM"; trap - EXIT
echo
echo "restored current shim"
