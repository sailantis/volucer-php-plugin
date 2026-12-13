#!/usr/bin/env bash
# Is the test run progressing, and what is it doing?
echo "== load"
sysctl -n vm.loadavg
echo
echo "== relevant processes"
ps -Ao pid,etime,pcpu,command | grep -E 'deps/[a-z_]+-[0-9a-f]{16}|cargo|rustc' | grep -v grep | cut -c1-150 | head -15
echo
echo "== how long has cargo been alive"
ps -Ao pid,etime,command | grep -E 'cargo test' | grep -v grep | cut -c1-120
