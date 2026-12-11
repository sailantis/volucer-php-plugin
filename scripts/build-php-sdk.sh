#!/usr/bin/env bash
# Build a PHP embed SDK from a source tree, for the volucer-php-plugin host.
#
#   scripts/build-php-sdk.sh ~/php-8.5.13 ~/php-sdk-8.5.13
#
# Produces the `UnixDevel` layout volucer-php-sdk::inspect expects:
#
#   <dest>/include/{main,Zend,TSRM,sapi}   headers
#   <dest>/lib/libphp.so                   shared ZTS embed engine
#
# `--enable-embed=shared` rather than `=static`: the static form needs a static archive of every
# PHP dependency (OpenSSL, ICU, libxml2, ...), which is what php-sdk's container pipeline exists to
# assemble. A shared build links the system libraries and is what a distribution-hosted Linux build
# can produce in minutes.
set -euo pipefail

SRC=${1:?usage: build-php-sdk.sh <php-source> <dest>}
DEST=${2:?usage: build-php-sdk.sh <php-source> <dest>}
JOBS=${JOBS:-$(nproc)}

SRC=$(cd "$SRC" && pwd)
mkdir -p "$(dirname "$DEST")"
DEST=$(cd "$(dirname "$DEST")" && pwd)/$(basename "$DEST")

echo "==> source  $SRC"
echo "==> dest    $DEST"
echo "==> jobs    $JOBS"

# The toolchain and dev headers a ZTS embed build needs. `bison` and `re2c` are deliberately NOT in
# this list: a release tarball ships pre-generated parsers, and only a git checkout regenerates them.
echo "==> checking build dependencies"
missing=()
for pkg in libxml2-dev libsqlite3-dev libonig-dev libzip-dev libpng-dev libssl-dev \
           libcurl4-openssl-dev pkg-config gcc g++ make; do
    if ! dpkg -s "$pkg" >/dev/null 2>&1 && ! command -v "$pkg" >/dev/null 2>&1; then
        missing+=("$pkg")
    fi
done
if [ ${#missing[@]} -gt 0 ]; then
    echo "missing: ${missing[*]}"
    echo "install with: sudo apt-get install -y ${missing[*]}"
    exit 1
fi
for cmd in gcc g++ make pkg-config; do
    command -v "$cmd" >/dev/null || { echo "missing $cmd"; exit 1; }
done

# `--disable-all` keeps the engine small and the build short; everything the host needs to serve a
# request is enabled explicitly. `--enable-embed=shared` implies the embed SAPI, whose only exported
# entry points are php_embed_init / php_embed_shutdown / php_embed_module.
cd "$SRC"
echo "==> configuring (ZTS, shared embed)"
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
    --with-openssl \
    --with-zlib \
    > "$DEST.configure.log" 2>&1 || { echo "configure failed:"; tail -30 "$DEST.configure.log"; exit 1; }

if ! grep -q '^#define ZTS 1' main/php_config.h; then
    echo "configure did not produce a ZTS engine (main/php_config.h has no '#define ZTS 1')"
    exit 1
fi

echo "==> building"
make -j"$JOBS" > "$DEST.make.log" 2>&1 || { echo "build failed:"; tail -40 "$DEST.make.log"; exit 1; }

echo "==> assembling $DEST"
rm -rf "$DEST"
mkdir -p "$DEST/lib" "$DEST/include"
# `make install` honours INSTALL_ROOT, which is what puts the headers where they can be copied from
# without touching /usr/local.
make install INSTALL_ROOT="$DEST.stage" > "$DEST.install.log" 2>&1 \
    || { echo "install failed:"; tail -20 "$DEST.install.log"; exit 1; }
cp -r "$DEST.stage/usr/local/include/php/." "$DEST/include/"
cp "$DEST.stage/usr/local/lib/libphp.so" "$DEST/lib/libphp.so"
rm -rf "$DEST.stage"

# The engine exports an accessor rather than the TLS variable; `volucer-php-sdk` decides the cache
# define from the linkage, and this check proves which linkage this SDK is.
if ! nm -D --defined-only "$DEST/lib/libphp.so" | grep -q ' tsrm_get_ls_cache$'; then
    echo "warning: libphp.so does not export tsrm_get_ls_cache; is this really a shared build?"
fi
for symbol in php_embed_init php_embed_shutdown php_embed_module; do
    if ! nm -D --defined-only "$DEST/lib/libphp.so" | grep -q " $symbol\$"; then
        echo "missing embed symbol $symbol"
        exit 1
    fi
done

echo "==> done"
echo "    headers: $(find "$DEST/include" -name php.h | head -1)"
echo "    engine:  $DEST/lib/libphp.so"
echo "verify with: cargo run -p volucer-php-sdk --example inspect -- $DEST"