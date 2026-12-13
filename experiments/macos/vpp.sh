#!/usr/bin/env bash
# Run the checkout at ~/vpp on the Mac and report the suite.
#
# Two things make this a script rather than an ssh one-liner. `ssh` gives a NON-LOGIN shell
# there, so /opt/local/bin (MacPorts) and ~/.cargo/bin (rustup) are not on PATH and `cargo`
# reads as missing on a machine that has it. And PowerShell consumes `$HOME` inside a
# double-quoted argument, so the SDK path has to be expanded remotely, not locally.
#
# Usage: vpp.sh [build|test|restart]
set -u
export PATH="$HOME/.cargo/bin:/opt/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export PHP_SDK_PATH="${PHP_SDK_PATH:-$HOME/php-sdk-test}"
export VOLUCER_REQUIRE_PHP=1
cd "$HOME/vpp" || exit 1

# `cc` does not track the shim's includes, so editing volucer_php.c alone leaves a stale
# artifact and tests pass for the wrong reason. Force the ffi crate on every build.
force_shim() {
    rm -rf target/release/build/volucer-php-ffi-*
}

case "${1:-build}" in
    build)
        force_shim
        cargo build --release -p volucer-php-module 2>&1 | grep -E 'Compiling volucer|Finished|error' 
        echo "== tsrm_shutdown linked?"
        nm -u target/release/libvolucer_php.dylib | grep -c tsrm_shutdown
        ;;
    test)
        force_shim
        cargo test --release --workspace 2>&1 | grep -E '^test result|^failures:' 
        ;;
    restart)
        MOD=$PWD/target/release/libvolucer_php.dylib
        BIN=$(ls target/release/deps/restart-* | grep -v '\.d$' | head -1)
        MallocScribble=1 MallocErrorAbort=1 \
        VOLUCER_RESTART_SCENARIO=restart VOLUCER_RESTART_MODULE="$MOD" \
            "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1 2>&1 | tail -25
        ;;
    *)
        echo "usage: $0 [build|test|restart]" >&2
        exit 2
        ;;
esac
