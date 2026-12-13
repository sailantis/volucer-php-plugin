#!/usr/bin/env bash
# ASan build of the restart suite, then run the two-round scenario until it reports.
#
# `-Zbuild-std` is needed on Darwin: a sanitizer build must rebuild the standard library with the
# same instrumentation, or it fails with "unable to build with the standard library".
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1

echo "== build"
RUSTFLAGS="-Zsanitizer=address" \
CFLAGS="-fsanitize=address -fno-omit-frame-pointer -g" \
    cargo +nightly build -p volucer-php-module --tests --release \
    --target x86_64-apple-darwin -Zbuild-std > /tmp/asan-build.log 2>&1
rc=$?
echo "build exit=$rc"
if [ $rc -ne 0 ]; then tail -25 /tmp/asan-build.log; exit 1; fi

BIN=$(ls target/x86_64-apple-darwin/release/deps/restart-* 2>/dev/null | grep -v '\.d$' | head -1)
MOD=$PWD/target/x86_64-apple-darwin/release/libvolucer_php.dylib
echo "bin=$BIN"
echo "module=$MOD (exists: $([ -f "$MOD" ] && echo yes || echo no))"

echo
echo "== run the scenario"
ASAN_OPTIONS=detect_leaks=0:abort_on_error=0:handle_segv=1:symbolize=1 \
VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 | head -70
