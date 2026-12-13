#!/usr/bin/env bash
# Show the sabotage failure's message, to confirm it fails for the stale-slot reason and not
# incidentally.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
cp "$SHIM" /tmp/vphp.orig
trap 'cp /tmp/vphp.orig "$SHIM"; touch "$SHIM"' EXIT
perl -0pi -e 's/^    vphp_deadline_release_all\(\);\n//m' "$SHIM"
touch "$SHIM"
cargo build --tests --release >/dev/null 2>&1
cargo test -p volucer-php-module --release --test restart -- an_engine_can_be_started_stopped_and_started_again --nocapture 2>&1 | tail -25
cp /tmp/vphp.orig "$SHIM"; touch "$SHIM"; trap - EXIT
