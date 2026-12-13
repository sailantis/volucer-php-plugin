#!/usr/bin/env bash
# The split that decides what the dlmopen finding is: one engine per namespace, alone.
#
# Four runs, each in its own process because a failure takes the process with it:
#   1. 8.5 by plain dlopen       -- the control: the shim and this engine work at all
#   2. 8.5 by dlmopen            -- does the namespace alone break it?
#   3. 8.4 by plain dlopen       -- is the second engine itself sound?
#   4. 8.4 by dlmopen            -- and in a namespace?
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=${WORK:-$HOME/dlmopen-probe}
mkdir -p "$WORK/scripts"
cd "$WORK"

gcc -O1 -Wall -o one-engine "$HERE/one-engine.c" -ldl || exit 1

run() {
    local label=$1 engine=$2 mode=$3
    echo
    echo "== $label"
    # No pipe, so no SIGPIPE and no lost output: the exit status of this subshell is the result.
    if [ "$mode" = base ]; then
        stdbuf -o0 -e0 ./one-engine "./shim-$engine.so" --base ./scripts
    else
        stdbuf -o0 -e0 ./one-engine "./shim-$engine.so" ./scripts
    fi
    echo "   exit=$?"
}

run "8.5.13, plain dlopen (control)" a base
run "8.5.13, dlmopen"               a newlm
run "8.4.24, plain dlopen (control)" b base
run "8.4.24, dlmopen"               b newlm
