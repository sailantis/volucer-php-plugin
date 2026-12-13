#!/usr/bin/env bash
# Build the shim on macOS and show the compiler's verdict.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
cargo build -p volucer-php-ffi --release 2>&1 | tail -40
