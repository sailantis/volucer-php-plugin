#!/usr/bin/env bash
# MallocScribble makes the restart crash deterministic and names the symptom:
#   Possible integer overflow in memory allocation (1431655765 * 32 + 32)
# 1431655765 is 0x55555555 -- the byte MallocScribble writes into freed memory. So something reads
# a freed pointer as a size. 32 bytes times a count: get the stack to see which hash.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1

BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

MallocScribble=1 MallocStackLogging=1 MallocErrorAbort=1 \
VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
lldb -b \
    -o "settings set target.env-vars MallocScribble=1 MallocErrorAbort=1" \
    -o "settings set target.env-vars VOLUCER_RESTART_SCENARIO=restart" \
    -o "settings set target.env-vars VOLUCER_RESTART_MODULE=$MOD" \
    -o run \
    -o 'thread backtrace -c 30' \
    -o quit -- \
    "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 \
  | grep -vE '^\(lldb\)' | tail -45
