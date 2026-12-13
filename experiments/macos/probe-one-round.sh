#!/usr/bin/env bash
# Both restart variants abort under MallocScribble, so the use-after-free is in the restart path
# itself and predates the deadline work. Narrow it: is it the *stop*, or the second *start*?
#
# "one" runs a single start/serve/stop and then exits -- no second start. If that also aborts,
# the fault is in the stop (or at exit); if it survives, the fault is the second start reusing
# something the stop freed.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib
TEST=crates/volucer-php-module/tests/restart.rs
cp "$TEST" /tmp/restart.current
trap 'cp /tmp/restart.current "$TEST"' EXIT

# Add a one-round variant to the child's scenario match.
perl -0pi -e 's/(        \/\/ The supervisor.s view, child one: die of a fault)/        "one" => {\n            module.start("", None).expect("the engine starts");\n            let body = serve(&module, &dir, 1);\n            module.stop().expect("the engine stops");\n            println!("ONE: {body}");\n        }\n\n$1/' "$TEST"
if ! grep -q '"one" =>' "$TEST"; then echo "edit did not apply"; exit 1; fi
cargo build --tests --release > /tmp/one.log 2>&1 || { echo "BUILD FAILED"; tail -15 /tmp/one.log; exit 1; }

run() {
    echo "== $1"
    MallocScribble=1 MallocErrorAbort=1 VOLUCER_RESTART_SCENARIO="$1" VOLUCER_RESTART_MODULE="$MOD" \
        "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
        | grep -vE '^running|^test result|^$' || true
    echo "   exit=$?"
}
run one
run restart

cp /tmp/restart.current "$TEST"
