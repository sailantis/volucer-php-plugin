#!/usr/bin/env bash
# The full workspace suite on macOS, with an engine linked and skips fatal.
# Output goes to a file as well as the terminal: a pipe into `head` truncates the run.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1

cargo test --workspace --release > /tmp/macos-full.log 2>&1
status=$?
echo "cargo exit=$status"
echo
echo "=== per-binary results"
grep -E '^\s+Running|^test result:' /tmp/macos-full.log
echo
echo "=== failures and panics"
grep -nE 'panicked|^failures:|^    [a-z_]+$|SIGSEGV|signal' /tmp/macos-full.log | head -20
echo
echo "=== totals"
grep -E '^test result:' /tmp/macos-full.log \
  | awk '{p+=$4; f+=$6; i+=$8} END {printf "passed=%d failed=%d ignored=%d\n", p, f, i}'
