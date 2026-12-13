#!/usr/bin/env bash
# The abort prints only the malloc message: the runtime aborts before the process can flush, so
# per-phase traces on stderr do not survive. Use a file instead, flushed and fsync'd per line.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib
LOG=/tmp/phase.log

cp "$SHIM" /tmp/vphp.current
trap 'cp /tmp/vphp.current "$SHIM"; touch "$SHIM"' EXIT
rm -f "$LOG"

perl -0pi -e 's/(static void set_last_error\(const char \*what\) \{)/static void phase(const char *what) {\n    FILE *f = fopen("\/tmp\/phase.log", "a");\n    if (f) { fprintf(f, "%s\\n", what); fflush(f); fsync(fileno(f)); fclose(f); }\n}\n\n$1/' "$SHIM"
perl -0pi -e 's/(VPHP_API int vphp_engine_start\(void\) \{)/$1\n    phase("engine_start enter");/' "$SHIM"
perl -0pi -e 's/(VPHP_API void vphp_engine_stop\(void\) \{)/$1\n    phase("engine_stop enter");/' "$SHIM"
perl -0pi -e 's/(    int modules_clean = 1;)/    phase("stop: before module_shutdown");\n$1/' "$SHIM"
perl -0pi -e 's/(    zend_try \{ php_module_shutdown\(\); \} zend_catch \{ modules_clean = 0; \} zend_end_try\(\);)/$1\n    phase("stop: after module_shutdown");/' "$SHIM"
perl -0pi -e 's/(    zend_try \{ sapi_shutdown\(\); \} zend_catch \{ \} zend_end_try\(\);)/    phase("stop: before sapi_shutdown");\n$1\n    phase("stop: after sapi_shutdown");/' "$SHIM"
perl -0pi -e 's/(    g_engine_thread = 0;)/    phase("stop: clearing state");\n$1/' "$SHIM"
perl -0pi -e 's/(VPHP_API int vphp_thread_attach\(void\) \{)/$1\n    phase("thread_attach enter");/' "$SHIM"

if ! grep -q 'phase("engine_start enter")' "$SHIM"; then echo "instrumentation did not apply"; exit 1; fi
touch "$SHIM"
cargo build --tests --release > /tmp/probe3.log 2>&1 || { echo "BUILD FAILED"; tail -20 /tmp/probe3.log; exit 1; }

MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 > /tmp/p3.out 2>&1
echo "exit=$?"
cat /tmp/p3.out
echo "--- phases reached"
cat "$LOG" 2>/dev/null || echo "(none written)"

cp /tmp/vphp.current "$SHIM"; touch "$SHIM"; trap - EXIT
