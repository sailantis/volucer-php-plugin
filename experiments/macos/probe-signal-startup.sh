#!/usr/bin/env bash
# The restart abort is in engine start #2, which calls zend_signal_startup() again. On Darwin PHP
# installs its handlers with sigaltstack + SA_ONSTACK, and the alternate signal stack is a
# process-global that is *not* reset by a shutdown. A second startup that re-registers it, or a
# handler that fires with a stale stack, is a plausible source of writes into freed memory.
#
# Test by removing the second zend_signal_startup() call. If the restart survives, the signal
# re-installation is the cause.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

cp "$SHIM" /tmp/vphp.current
trap 'cp /tmp/vphp.current "$SHIM"; touch "$SHIM"' EXIT

run_child() {
    MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
        "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
        | grep -vE '^$|^running|^test result'
}

echo "== control"
run_child

echo
echo "== experiment: zend_signal_startup() only on the first engine"
perl -0pi -e 's/(    zend_signal_startup\(\);)/    if (!g_signal_installed_once) { g_signal_installed_once = 1; zend_signal_startup(); }/' "$SHIM"
perl -0pi -e 's/(static int g_engine_running;)/$1\nstatic int g_signal_installed_once;/' "$SHIM"
if ! grep -q 'g_signal_installed_once' "$SHIM"; then echo "edit did not apply"; exit 1; fi
touch "$SHIM"
cargo build --tests --release > /tmp/e3.log 2>&1 || { echo "BUILD FAILED"; tail -20 /tmp/e3.log; exit 1; }
run_child

cp /tmp/vphp.current "$SHIM"; touch "$SHIM"; trap - EXIT
