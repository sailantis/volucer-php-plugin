#!/usr/bin/env bash
# What is the *honest* state of the restart case on macOS now that the test enables the allocator
# check? Run the file three times and show the outcome plus the assertion message.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1

for i in 1 2 3; do
    echo "== run $i"
    cargo test -p volucer-php-module --release --test restart > "/tmp/rst-$i.log" 2>&1
    echo "   exit=$?"
    grep -E '^test result' "/tmp/rst-$i.log"
    grep -E 'overflow|exited with|signal' "/tmp/rst-$i.log" | head -3
done
