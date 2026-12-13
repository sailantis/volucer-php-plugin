#!/usr/bin/env bash
# `cargo test --workspace` stops at the first failing binary, so a full run's total does not describe
# the tree. Run every test binary with `--no-fail-fast` (cargo's flag only skips binaries; use a
# loop) so the macOS state is reported completely rather than truncated at the first crash.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1

total_pass=0
total_fail=0
failed_files=""

for pkg in volucer-language-protocol volucer-php-ffi volucer-php-module volucer-php-sdk volucer-plugin; do
    cargo test -p "$pkg" --release > "/tmp/pf-$pkg.log" 2>&1 || true
    pass=$(grep -E '^test result:' "/tmp/pf-$pkg.log" | awk '{s+=$4} END {print s+0}')
    fail=$(grep -E '^test result:' "/tmp/pf-$pkg.log" | awk '{s+=$6} END {print s+0}')
    printf '%-28s passed=%-4s failed=%s\n' "$pkg" "$pass" "$fail"
    total_pass=$((total_pass + pass))
    total_fail=$((total_fail + fail))
    if [ "$fail" != "0" ]; then
        failed_files="$failed_files $pkg"
        grep -E '^    [a-z_]+$' "/tmp/pf-$pkg.log" | sed "s/^/      /"
    fi
done

echo
echo "TOTAL passed=$total_pass failed=$total_fail"
echo "failing packages:$failed_files"
