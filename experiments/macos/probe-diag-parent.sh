#!/usr/bin/env bash
# The child exits 0 by hand but is killed when spawned by the parent test. Reproduce the parent
# from the shell: same binary, same args, same env, same cwd -- and add a mode that keeps the
# parent's environment (including whatever libtest sets).
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
export PATH="$HOME/.cargo/bin:$PATH"
cd ~/volucer-php-plugin || exit 1

echo "== parent run (the real thing), full output to a file"
cargo test -p volucer-php-module --release --test diagnostics -- a_declared_extension_that_did_not_load_refuses_the_start --nocapture \
    > /tmp/diag-parent.log 2>&1
echo "cargo exit=$?"
cat /tmp/diag-parent.log

echo
echo "== the child, with VOLUCER_REQUIRE_PHP unset (what the parent does) and the absolute ext dir"
BIN=$PWD/target/release/deps/diagnostics-a3745989e2d3d49e
EXTDIR=$PWD/target/release/build/volucer-php-module-cc0382e48d6f1eb3/out
env -u VOLUCER_REQUIRE_PHP \
    VOLUCER_DIAGNOSTICS_SCENARIO=mismatched_extension \
    VOLUCER_DIAG_EXT_DIR="$EXTDIR" VOLUCER_DIAG_EXT_NAME=volucer_mismatch \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1
echo "child exit=$?"
