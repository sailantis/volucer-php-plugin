#!/usr/bin/env bash
# Where exactly does the second engine die?
#
# The experiment printed "A started" and then nothing, so the failure is inside B's engine_start inside its
# own link map. A stack trace is the only way to tell "the loader handed PHP the wrong symbols" from "the
# second libc copy never had its per-process state initialised" -- two findings with very different
# consequences, and the second one is the documented dlmopen hazard rather than a bug in this code.
set -uo pipefail
WORK=${WORK:-$HOME/dlmopen-probe}
cd "$WORK" || exit 1

if ! command -v gdb >/dev/null; then
    echo "gdb is not installed; installing"
    sudo apt-get update -qq && sudo apt-get install -y -qq gdb
fi

echo "== running under gdb, printing every thread's stack on the first fault"
gdb -q -batch \
    -ex 'set confirm off' \
    -ex 'set pagination off' \
    -ex 'run' \
    -ex 'echo \n===== backtrace =====\n' \
    -ex 'bt' \
    -ex 'echo \n===== all threads =====\n' \
    -ex 'thread apply all bt' \
    -ex 'echo \n===== the faulting instruction =====\n' \
    -ex 'x/6i $pc-12' \
    -ex 'echo \n===== registers =====\n' \
    -ex 'info registers rax rbx rcx rdx rsi rdi rbp rsp' \
    --args ./experiment ./shim-a.so ./shim-b.so ./scripts 2>&1 | tail -70
