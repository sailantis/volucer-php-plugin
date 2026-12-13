#!/usr/bin/env bash
# Build a PHP embed SDK from a source tree, for the volucer-php-plugin crates.
#
#   scripts/build-php-sdk.sh ~/php-8.5.13 ~/php-sdk-8.5.13 [static|shared]
#
# Produces the `UnixDevel` layout volucer-php-sdk::inspect expects:
#
#   <dest>/include/{main,Zend,TSRM,sapi,ext}   headers
#   <dest>/lib/libphp.a   (static)  or  libphp.so   (shared)
#
# **Which mode, for which crate.** Both crates link the same engine; they need
# opposite linkages, and the reason is the container rather than the engine:
#
#   - `volucer-php-ffi` (a test host and an example executable) uses `static`.
#     One self-contained binary per PHP version, no LD_LIBRARY_PATH, no rpath,
#     no engine shared object to ship beside it. A statically linked executable
#     exports no dynamic symbols by default, so build.rs links with
#     --export-dynamic on Unix; measured working for both `extension=` in
#     php.ini and `dl()` at run time.
#
#   - `volucer-php-module` (a loadable .so/.dll) requires `shared`. A Rust
#     cdylib exports only its own #[no_mangle] items, so a statically linked
#     engine would be invisible to PHP extensions loaded later — measured as one
#     exported symbol, with and without --export-dynamic, on Linux and Windows.
#     `-rdynamic` cannot fix it (rustc's own `local: *` version script wins) and
#     a second version script is rejected by GNU ld. With a shared engine the
#     module exports only its ABI and lists the engine as NEEDED, which is what
#     lets an extension resolve against it. The module's build.rs refuses a
#     static SDK with that explanation rather than producing a broken artifact.
#
# For the module, and therefore for a host that loads it:
#
#   PHP_SDK_PATH=~/php-sdk-8.5.13 cargo build -p volucer-php-module
#
# For the FFI crate's tests and examples:
#
#   PHP_SDK_PATH=~/php-sdk-static-8.5.13 cargo test -p volucer-php-ffi
#
# Notes:
#   - Debian's libonig-dev and libzip-dev ship only .so files, so a static
#     engine's mbstring and zip objects cannot be resolved statically. libonig
#     is linked as a shared library at run time instead, which is why the static
#     host has one runtime dependency.
#   - bison and re2c are NOT needed: a release tarball ships pre-generated
#     parsers, and only a git checkout regenerates them.
#   - ext/ headers are copied from the source tree because `make install` does
#     not install them, and volucer_php.c includes ext/standard/dl.h.
#   - a `shared` build is the one that can also be used to run the module's
#     extension proof: build a test extension against <dest>/include, then point
#     VOLUCER_TEST_EXTENSION_DIR at it.
set -euo pipefail

SRC=${1:?usage: build-php-sdk.sh <php-source> <dest> [static|shared]}
DEST=${2:?usage: build-php-sdk.sh <php-source> <dest> [static|shared]}
MODE=${3:-static}
JOBS=${JOBS:-$(nproc)}

case "$MODE" in
    static|shared) ;;
    *) echo "mode must be 'static' or 'shared', not '$MODE'"; exit 1 ;;
esac

SRC=$(cd "$SRC" && pwd)
mkdir -p "$(dirname "$DEST")"
DEST=$(cd "$(dirname "$DEST")" && pwd)/$(basename "$DEST")

echo "==> source  $SRC"
echo "==> dest    $DEST"
echo "==> mode    $MODE"
echo "==> jobs    $JOBS"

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

# `--disable-all` keeps the engine small and the build short; everything the host
# needs to serve a request is enabled explicitly.
cd "$SRC"
echo "==> configuring (ZTS, $MODE embed)"
./configure \
    --enable-embed="$MODE" \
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
# `make install` honours INSTALL_ROOT, which is what puts the headers somewhere
# they can be copied from without touching /usr/local.
make install INSTALL_ROOT="$DEST.stage" > "$DEST.install.log" 2>&1 \
    || { echo "install failed:"; tail -20 "$DEST.install.log"; exit 1; }
cp -r "$DEST.stage/usr/local/include/php/." "$DEST/include/"
cp "$DEST.stage/usr/local/lib/libphp."* "$DEST/lib/" 2>/dev/null || true
rm -rf "$DEST.stage"

# `make install` does not install extension headers, and volucer_php.c needs
# ext/standard/dl.h to expose dl() - the only hook that can register a global
# function during MINIT.
if [ ! -f "$DEST/include/ext/standard/dl.h" ]; then
    echo "==> adding extension headers"
    mkdir -p "$DEST/include/ext"
    cp -r "$SRC/ext/." "$DEST/include/ext/"
    find "$DEST/include/ext" -name '.libs' -type d -prune -exec rm -rf {} + 2>/dev/null || true
    find "$DEST/include/ext" \( -name '*.o' -o -name '*.lo' -o -name '*.la' \) -delete 2>/dev/null || true
fi

if [ ! -f "$DEST/include/ext/standard/dl.h" ]; then
    echo "missing ext/standard/dl.h; dl() cannot be registered and the host will not build"
    exit 1
fi

ENGINE=$(ls "$DEST/lib/libphp."* 2>/dev/null | head -1)
if [ -z "$ENGINE" ]; then
    echo "no engine in $DEST/lib"
    exit 1
fi

# **Match against captured output, never `nm ... | grep -q`.**
#
# Under `set -o pipefail`, `grep -q` exits at the first match, and if `nm` has not finished writing its
# table by then it dies of SIGPIPE (141). The pipeline's status is then 141, `!` turns that into success,
# and this script reports a symbol as missing that is present. It is not a race that resolves in favour of
# the correct answer: measured 10/10 false negatives against both a 20,801-symbol and a 15,935-symbol
# engine, because either is far larger than one pipe buffer. So the assertion below failed on every real
# engine it was ever pointed at -- the two SDKs on this machine were built before the assertion existed,
# which is the only reason they exist.
#
# Capturing the table once removes the pipe entirely, and is also what keeps `-D` from being dropped:
# the dynamic table is what `dlsym` sees, the full table is what a static archive has.
DYNAMIC_SYMBOLS=
FULL_SYMBOLS=
dynamic_symbols() {
    if [ -z "$DYNAMIC_SYMBOLS" ]; then
        DYNAMIC_SYMBOLS=$(nm -D --defined-only "$ENGINE" 2>/dev/null)
    fi
    printf '%s\n' "$DYNAMIC_SYMBOLS"
}
full_symbols() {
    if [ -z "$FULL_SYMBOLS" ]; then
        FULL_SYMBOLS=$(nm --defined-only "$ENGINE" 2>/dev/null)
    fi
    printf '%s\n' "$FULL_SYMBOLS"
}

for symbol in php_embed_init php_embed_shutdown; do
    # The dynamic table for a shared engine (that is what the loader resolves), the full one otherwise.
    # The capture is into a variable rather than a condition on a pipeline, because a condition would read
    # `grep -q` again: `|| true` covers "no match", and reading the whole table means nothing upstream can
    # be killed early.
    if [ "$MODE" = "shared" ]; then
        match=$(dynamic_symbols | grep -E " $symbol\$" || true)
    else
        match=$(full_symbols | grep -E " $symbol\$" || true)
    fi
    if [ -z "$match" ]; then
        echo "missing embed symbol $symbol in $ENGINE"
        exit 1
    fi
done

if [ "$MODE" = "shared" ]; then
    if [ -z "$(dynamic_symbols | grep -E ' tsrm_get_ls_cache$' || true)" ]; then
        echo "warning: $ENGINE does not export tsrm_get_ls_cache; is this really shared?"
    fi
    # What the module needs, checked here so a broken SDK fails at build time
    # rather than at an operator's first extension load. A module is a cdylib and
    # exports only its own ABI, so the engine must be a dependency it can name.
    #
    # Captured rather than piped for the same reason as the symbol checks above: this reads a few dozen
    # lines today, but the pattern is only safe while the producer's output fits one pipe buffer, and a
    # future `readelf` flag that prints more would turn it into the same silent false negative.
    dynamic_section=$(readelf -d "$ENGINE" 2>/dev/null || true)
    case "$dynamic_section" in
        *SONAME*) ;;
        *) echo "warning: $ENGINE has no SONAME; the module's NEEDED entry would name a path" ;;
    esac
else
    # A static archive must define the TSRM cache itself, which is exactly what
    # makes ZEND_ENABLE_STATIC_TSRMLS_CACHE correct for this linkage. It is a
    # thread-local variable, so nm reports it with a lower-case letter and no
    # address of its own; matching on case here would miss the B that proves it.
    if [ -z "$(full_symbols | grep -E ' [BbDd] _tsrm_ls_cache$' || true)" ]; then
        echo "warning: $ENGINE does not define _tsrm_ls_cache; the static-cache define would be wrong"
    fi
fi

echo "==> done"
echo "    headers: $DEST/include/main/php.h"
echo "    engine:  $ENGINE ($(du -h "$ENGINE" | cut -f1))"
echo "verify with: cargo run -p volucer-php-sdk --example inspect -- $DEST"
if [ "$MODE" = "shared" ]; then
    echo "build the loadable module with: PHP_SDK_PATH=$DEST cargo build -p volucer-php-module"
    echo "prove it end to end with:       PHP_SDK_PATH=$DEST cargo run -p volucer-php-module --example direct_load"
else
    echo "build the FFI tests with:       PHP_SDK_PATH=$DEST cargo test -p volucer-php-ffi"
    echo "note: this static SDK cannot back volucer-php-module; see the header."
fi
