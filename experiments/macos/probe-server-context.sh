#!/usr/bin/env bash
# The second start crashes under MallocScribble; one start/stop does not. Prime suspect: shim state
# that outlives an engine but describes it.
#
#   g_exit_handlers     points the unwind-exit class at a STATIC handler table, and a copy of
#                       PHP's original free_obj. On restart the class entry is recreated and
#                       install_exit_observer() runs again -- if it early-returns for any reason the
#                       class keeps pointing at a table whose g_exit_orig_free came from the previous
#                       engine.
#   g_server_context_marker  passed to the SAPI as SG(server_context); a stale address is harmless.
#   g_module_count, g_missing, g_report  bookkeeping only.
#
# Test the first by making install_exit_observer() unconditional, which removes the early-return
# path entirely, and see whether the restart stops aborting.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

cp "$SHIM" /tmp/vphp.current
trap 'cp /tmp/vphp.current "$SHIM"; touch "$SHIM"' EXIT

echo "== control: current code"
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 | grep -vE '^$|^running|^test result'

echo
echo "== experiment: stop passing SG(server_context) at all"
perl -0pi -e 's/    SG\(server_context\) = &g_server_context_marker;\n//' "$SHIM"
perl -0pi -e 's/(    g_sapi_module\s*=\s*|)(?<![a-z_])SG\(server_context\) = &g_server_context_marker;//' "$SHIM"
grep -n 'g_server_context_marker' "$SHIM" | head
touch "$SHIM"
cargo build --tests --release > /tmp/e1.log 2>&1 || { echo "BUILD FAILED"; tail -15 /tmp/e1.log; exit 1; }
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 | grep -vE '^$|^running|^test result'

cp /tmp/vphp.current "$SHIM"; touch "$SHIM"; trap - EXIT
