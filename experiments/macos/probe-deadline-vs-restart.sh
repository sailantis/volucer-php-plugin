#!/usr/bin/env bash
# Settle whether the pre-existing restart UAF has anything to do with deadlines.
#
# Variant A: the ORIGINAL restart scenario -- one un-timed request per round.
# Variant B: the strengthened one -- a timed and an un-timed request per round.
# Both under MallocScribble, which makes the use-after-free deterministic.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib
TEST=crates/volucer-php-module/tests/restart.rs

cp "$TEST" /tmp/restart.current
trap 'cp /tmp/restart.current "$TEST"' EXIT

echo "== variant B: strengthened (timed + un-timed per round), current code"
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
    | grep -vE '^running|^test result|^$'

echo
echo "== variant A: original (one un-timed request per round)"
perl -0pi -e 's/let body = serve_timed\(&module, &dir, round\);/let body = serve(\&module, \&dir, round);/' "$TEST"
if ! grep -q 'let body = serve(&module, &dir, round);' "$TEST"; then echo "edit did not apply"; exit 1; fi
cargo build --tests --release > /tmp/va.log 2>&1 || { echo "BUILD FAILED"; tail -15 /tmp/va.log; exit 1; }
MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
    | grep -vE '^running|^test result|^$'

cp /tmp/restart.current "$TEST"
echo
echo "(restored the strengthened test)"
