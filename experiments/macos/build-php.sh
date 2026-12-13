#!/usr/bin/env bash
# Configure and build PHP 8.5.13 as a shared ZTS embed engine on macOS, then report the facts
# the repo's scripts currently assume and that Darwin does not necessarily provide.
#
# Not the repo's script -- a measurement run, so the port is written against what is there.
set -euo pipefail
PATH="/opt/local/bin:/opt/local/sbin:$PATH"
# macOS ships no `.pc` files at all, so every `--with-*` that asks pkg-config for its dependency
# needs MacPorts' copies. `openssl3` keeps its `.pc` files under `libexec`, which is why it is a
# separate entry rather than being found by the same prefix.
export PKG_CONFIG_PATH="/opt/local/libexec/openssl3/lib/pkgconfig:/opt/local/lib/pkgconfig:${PKG_CONFIG_PATH:-}"

SRC=${1:-$HOME/php-src/php-8.5.13}
OUT=${2:-$HOME/php-build-macos}

cd "$SRC"
echo "==> configure"
./configure \
    --enable-embed=shared \
    --enable-zts \
    --disable-cgi \
    --disable-cli \
    --disable-phpdbg \
    --without-pear \
    --disable-all \
    --enable-session \
    --enable-mbstring \
    --enable-ctype \
    --enable-tokenizer \
    --enable-filter \
    --enable-pdo \
    --with-pdo-sqlite \
    --enable-opcache \
    --with-openssl=/opt/local/libexec/openssl3 \
    --with-zlib \
    > "$OUT.configure.log" 2>&1 || {
        echo "configure FAILED; last 40 lines:"; tail -40 "$OUT.configure.log"; exit 1; }

grep -E '^(checking for ZTS|checking whether to enable|PHP Version)' "$OUT.configure.log" | head

echo "==> make -j$(sysctl -n hw.ncpu)"
make -j"$(sysctl -n hw.ncpu)" > "$OUT.make.log" 2>&1 || {
    echo "make FAILED; last 60 lines:"; tail -60 "$OUT.make.log"; exit 1; }
echo "==> make ok"
