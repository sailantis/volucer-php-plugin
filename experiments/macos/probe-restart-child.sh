#!/usr/bin/env bash
# The sabotage failure is in the CHILD (that is where the two rounds run), so the parent's panic
# is what carries it. Run the child directly under sabotage to see its message.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$(ls -d target/release/libvolucer_php.so target/release/libvolucer_php.dylib 2>/dev/null | head -1)

cp "$SHIM" /tmp/vphp.orig
trap 'cp /tmp/vphp.orig "$SHIM"; touch "$SHIM"' EXIT
perl -0pi -e 's/^    vphp_deadline_release_all\(\);\n//m' "$SHIM"
touch "$SHIM"
cargo build --tests --release >/dev/null 2>&1 || { echo "build failed"; exit 1; }

echo "bin=$BIN  module=$MOD"
VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$PWD/$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1
echo "child exit=$?"

cp /tmp/vphp.orig "$SHIM"; touch "$SHIM"; trap - EXIT
