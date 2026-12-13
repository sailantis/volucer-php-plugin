#!/usr/bin/env bash
# The sanitizer build failed on an ASan runtime version mismatch:
#   "___asan_version_mismatch_check_apple_clang_1400", referenced from _asan.module_ctor
# because rustc's nightly runtime is a newer clang's. Rather than fight that, instrument only the
# C shim's *own* allocations path differently: run the scenario many times and catch a real
# crash with a core-style report from libmalloc. macOS ships `MallocScribble` and
# `MallocGuardEdges`, which overwrite freed memory and guard boundaries -- exactly what turns a
# use-after-free of a freed TSRM block into a deterministic abort.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1

BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib
echo "bin=$BIN"

for envset in "MallocScribble=1" "MallocScribble=1 MallocGuardEdges=1" "MallocScribble=1 MallocGuardEdges=1 MallocErrorAbort=1"; do
    echo
    echo "== $envset"
    for attempt in 1 2 3 4 5 6; do
        out=$(env $envset \
            VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
            "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1)
        rc=$?
        if [ $rc -ne 0 ]; then
            echo "   attempt $attempt exit=$rc"
            echo "$out" | tail -20
            break
        fi
        printf '   attempt %s ok\n' "$attempt"
    done
done
