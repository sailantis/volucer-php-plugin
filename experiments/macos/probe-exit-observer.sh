#!/usr/bin/env bash
# Second start crashes under MallocScribble; a single start/stop does not. Prime suspect:
# install_exit_observer() points the unwind-exit class's default_object_handlers at the STATIC
# g_exit_handlers and stores PHP's original free_obj in g_exit_orig_free. A restart creates a new
# class entry and runs the observer again -- but if the class survives the restart (or the
# handler table is consulted for an object allocated by the old engine) the static table names a
# free_obj belonging to a free'd engine.
#
# Test: skip install_exit_observer() entirely. If the restart stops aborting, that is the cause;
# if it still aborts, it is elsewhere and the observer is exonerated.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

cp "$SHIM" /tmp/vphp.current
trap 'cp /tmp/vphp.current "$SHIM"; touch "$SHIM"' EXIT

echo "== control: current code, with the observer"
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 | grep -vE '^$|^running|^test result'

echo
echo "== experiment: install_exit_observer() does nothing"
perl -0pi -e 's/(static void install_exit_observer\(void\) \{)/$1\n    return;   \/* experiment *\//' "$SHIM"
if ! grep -q 'return;   /\* experiment \*/' "$SHIM"; then echo "edit did not apply"; exit 1; fi
touch "$SHIM"
cargo build --tests --release > /tmp/e2.log 2>&1 || { echo "BUILD FAILED"; tail -20 /tmp/e2.log; exit 1; }
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 | grep -vE '^$|^running|^test result'

cp /tmp/vphp.current "$SHIM"; touch "$SHIM"; trap - EXIT
