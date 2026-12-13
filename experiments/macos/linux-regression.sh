#!/usr/bin/env bash
# The Linux suite against a real shared engine, to prove the timeout rework did not break the
# platform where it already worked.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-8.5.13/php"
export VOLUCER_REQUIRE_PHP=1
export LD_LIBRARY_PATH="$PHP_SDK_PATH/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
cd /mnt/e/Sailantis/volucer-php-plugin || exit 1

echo "engine: $(ls "$PHP_SDK_PATH/lib")"
echo "glibc:  $(ldd --version | head -1)"

cargo test --workspace --release > /tmp/linux-full.log 2>&1
echo "cargo exit=$?"
echo
grep -E '^test result:' /tmp/linux-full.log
echo
echo "=== failures"
grep -nE 'panicked|^failures:|SIGSEGV|signal' /tmp/linux-full.log | head -20
echo
grep -E '^test result:' /tmp/linux-full.log \
  | awk '{p+=$4; f+=$6; i+=$8} END {printf "passed=%d failed=%d ignored=%d\n", p, f, i}'
echo
echo "=== the timeout tests specifically"
grep -E 'deadline|timeout' /tmp/linux-full.log | grep -E '^test' | head
