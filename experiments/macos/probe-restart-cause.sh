#!/usr/bin/env bash
# MallocScribble turns the intermittent restart crash into a deterministic abort naming a freed
# 0x55555555 as a hash's element count. Test the two candidate causes in order of cheapness.
#
# Candidate 1: the engine-start `zend_try` around php_request_startup() writes EG(bailout) through
#              `tsrm_get_ls_cache()`'s fast cache, which `tsrm_shutdown()` invalidates -- the shim's
#              own comment records that this exact guard corrupted memory during startup in the
#              other position. If a previous engine's fast cache is still what the macro reads,
#              the write lands in freed storage and scribbling catches it.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

run_scenario() {
    MallocScribble=1 MallocErrorAbort=1 \
    VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
        "$1" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
        | grep -vE '^running|^test |^$|^test result'
}

echo "== baseline (current code)"
run_scenario "$BIN"

cp "$SHIM" /tmp/vphp.orig
trap 'cp /tmp/vphp.orig "$SHIM"; touch "$SHIM"' EXIT

echo
echo "== candidate 1: drop the zend_try around the warm-up request at engine start"
perl -0pi -e 's/    zend_try \{\n        if \(php_request_startup\(\) == SUCCESS\) \{\n            install_exit_observer\(\);\n            SG\(server_context\) = NULL;\n            php_request_shutdown\(NULL\);\n        \}\n    \} zend_catch \{\n(?:.*\n)*?    \} zend_end_try\(\);/    if (php_request_startup() == SUCCESS) {\n        install_exit_observer();\n        SG(server_context) = NULL;\n        php_request_shutdown(NULL);\n    }/m' "$SHIM"
if grep -q 'zend_catch {' "$SHIM" && ! grep -q 'install_exit_observer();\n        SG' "$SHIM"; then :; fi
echo "   changed: $(git diff --stat -- "$SHIM" | tail -1)"
touch "$SHIM"
cargo build --tests --release > /tmp/c1.log 2>&1 || { echo "BUILD FAILED"; tail -15 /tmp/c1.log; exit 1; }
run_scenario "$BIN"

cp /tmp/vphp.orig "$SHIM"; touch "$SHIM"; trap - EXIT
