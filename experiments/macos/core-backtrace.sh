#!/usr/bin/env bash
# lldb cannot launch a debuggee that itself forks here ("cannot get permission to debug
# processes"), so use a core dump instead: set the core limit, let the child abort under
# MallocScribble, then read /tmp/core* with lldb.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1

BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
MOD=$PWD/target/release/libvolucer_php.dylib

rm -f /tmp/core.* /tmp/rt.core
cd /tmp || exit 1
ulimit -c unlimited
MallocScribble=1 MallocErrorAbort=1 \
VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
    "$OLDPWD/$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 | tail -5
echo "exit=$?"
ls -la /tmp/core* 2>/dev/null || echo "no core (cores may be disabled by the kernel)"

core=$(ls -t /tmp/core* 2>/dev/null | head -1)
if [ -n "$core" ]; then
    echo "== backtrace from $core"
    lldb -c "$core" -b -o 'thread backtrace -c 30' -o quit 2>&1 | tail -40
fi
