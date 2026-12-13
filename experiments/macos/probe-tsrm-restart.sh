#!/usr/bin/env bash
# Both the pre-change shim and the new one abort identically under MallocScribble with
#   Possible integer overflow in memory allocation (1431655765 * 32 + 32)
# so the use-after-free is pre-existing and the macOS port exposed it.
#
# 1431655765 is 0x55555555 (MallocScribble's fill for freed memory) and 32 is sizeof(Bucket) on a
# 64-bit build, so this is `zend_hash_init` being given a scribbled nTableSize. The question is
# which hash. The cheapest decisive probe: is the *executor globals pointer* the same object
# before and after a restart, and did php_tsrm_startup() succeed the second time?
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

cp "$SHIM" /tmp/vphp.current
trap 'cp /tmp/vphp.current "$SHIM"; touch "$SHIM"' EXIT

# Report what start 2 inherits. Printed to stderr so libtest's stdout capture does not eat it.
perl -0pi -e 's/(    if \(!php_tsrm_startup\(\)\) \{)/    fprintf(stderr, "[probe] php_tsrm_startup -> about to run; ls_cache=%p\\n", (void *)tsrm_get_ls_cache());\n$1/' "$SHIM"
perl -0pi -e 's/(    zend_signal_startup\(\);)/    fprintf(stderr, "[probe] after tsrm_startup: ls_cache=%p executor_globals=%p\\n", (void *)tsrm_get_ls_cache(), (void *)ZEND_MODULE_GLOBALS_BULK(executor));\n$1/' "$SHIM"
perl -0pi -e 's/(    SG\(options\) \|= SAPI_OPTION_NO_CHDIR;)/    fprintf(stderr, "[probe] after module_startup: ls_cache=%p executor_globals=%p\\n", (void *)tsrm_get_ls_cache(), (void *)ZEND_MODULE_GLOBALS_BULK(executor));\n$1/' "$SHIM"
if ! grep -q '\[probe\]' "$SHIM"; then echo "instrumentation did not apply"; exit 1; fi
touch "$SHIM"
cargo build --tests --release > /tmp/probe-build.log 2>&1 || { echo "BUILD FAILED"; tail -20 /tmp/probe-build.log; exit 1; }

echo "== without MallocScribble (the normal case, which mostly works by luck)"
VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
    | grep -E 'probe|ROUND|overflow' 

echo
echo "== with MallocScribble"
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
    | grep -E 'probe|ROUND|overflow'

cp /tmp/vphp.current "$SHIM"; touch "$SHIM"; trap - EXIT
