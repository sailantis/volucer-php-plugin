#!/usr/bin/env bash
# The core glob matched my own script and no core was written (macOS needs
# /cores/core.<pid> and a launchd-provided limit). Instead: run the child with MallocScribble and
# capture the abort's own message plus the process's image list at fault, by asking lldb to attach
# to the *crashed* child. Attaching needs a TTY permission, so use `sudo lldb` -- which this host
# permits passwordless -- with a delay long enough for the child to be running.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1

BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

# The child aborts on its own; capture what the runtime says, plus the PHP-side counters that
# identify which structure is corrupt. The message names the *size*, and the size names the field.
echo "== three runs, MallocScribble, no debugger"
for i in 1 2 3; do
    MallocScribble=1 MallocErrorAbort=1 \
    VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
        "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
        | grep -vE '^running|^test |^$|^test result'
    echo "   --- run $i exit=$?"
done
