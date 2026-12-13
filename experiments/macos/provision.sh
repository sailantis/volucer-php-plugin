#!/usr/bin/env bash
# Provision a macOS build host for volucer-php-plugin.
#
# Runs unattended. Installs rustup, then the MacPorts dependencies PHP's configure needs that
# macOS does not ship: oniguruma (mbstring), openssl3 (openssl extension). libxml2, sqlite3 and
# zlib come from the Command Line Tools SDK.
#
# Deliberately not Homebrew: this host has none and, per the operator, it does not work there.
# MacPorts lives at /opt/local, which is not on a non-login PATH.
set -euo pipefail

PATH="/opt/local/bin:/opt/local/sbin:$PATH"

echo "==> host"
uname -m
sw_vers -productVersion
echo "    cores: $(sysctl -n hw.ncpu)  mem: $(( $(sysctl -n hw.memsize) / 1073741824 )) GiB"

echo "==> Command Line Tools"
xcode-select -p
clang --version | head -1

if ! command -v cargo >/dev/null 2>&1 && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
    echo "==> installing rustup"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o /tmp/rustup-init.sh
    sh /tmp/rustup-init.sh -y --default-toolchain stable --profile minimal
else
    echo "==> rust present at $(command -v cargo 2>/dev/null || echo "$HOME/.cargo/bin/cargo")"
fi
export PATH="$HOME/.cargo/bin:$PATH"
cargo --version
rustc --version

echo "==> dependencies via MacPorts"
# `port install` is idempotent: an active port is reported and skipped.
#
# `oniguruma6`, not `oniguruma`: MacPorts 2.12 splits the library by ABI version, and the
# unversioned name is a hard "Port oniguruma not found". PHP's configure looks for the header
# only, so either ABI is accepted -- but the library that ends up on the link line is the one
# `pkg-config --libs oniguruma` names, which is why pkgconfig is installed in the same breath.
sudo port -q install pkgconfig oniguruma6 openssl3

echo "==> what configure will find"
for p in /opt/local/bin/pkg-config /opt/local/include/oniguruma.h \
         /opt/local/lib/libonig.dylib /opt/local/include/openssl/ssl.h; do
    if [ -e "$p" ]; then echo "    ok      $p"; else echo "    MISSING $p"; fi
done
if command -v xml2-config >/dev/null; then
    echo "    ok      libxml2 $(xml2-config --version)"
else
    echo "    MISSING libxml2"
fi
sdk=$(xcrun --show-sdk-path)
for h in sqlite3.h zlib.h; do
    if [ -e "$sdk/usr/include/$h" ]; then echo "    ok      $h (SDK)"; else echo "    MISSING $h"; fi
done

echo "==> done"
