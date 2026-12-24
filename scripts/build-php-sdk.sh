#!/usr/bin/env bash
# Build a PHP embed SDK from a source tree, for the volucer-php-plugin crates.
#
#   scripts/build-php-sdk.sh ~/php-8.5.13 ~/php-sdk-8.5.13 [static|shared] [zts|nts]
#
# The fourth argument selects the thread model, and it is a *build* choice, not a feature flag:
# ZTS and NTS produce different binaries whose extensions cannot be mixed. The default is `zts`,
# because a loadable module needs an engine that can serve several lanes.
#
# **When NTS is the right choice.** A distribution's PHP is NTS, and its extensions are compiled
# against the NTS module API, so an NTS engine is the one that can load them. It can also serve
# exactly one thread, which is why an NTS engine belongs in a process of its own — the `host`
# binary, never the module. That asymmetry is the reason the argument exists rather than a global
# default: the module must be ZTS.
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

SRC=${1:?usage: build-php-sdk.sh <php-source> <dest> [static|shared] [zts|nts]}
DEST=${2:?usage: build-php-sdk.sh <php-source> <dest> [static|shared] [zts|nts]}
MODE=${3:-static}
THREADING=${4:-zts}

# `nproc` is GNU coreutils; macOS has `sysctl -n hw.ncpu` and nothing else.
JOBS=${JOBS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)}

case "$MODE" in
    static|shared) ;;
    *) echo "mode must be 'static' or 'shared', not '$MODE'"; exit 1 ;;
esac
case "$THREADING" in
    zts|nts) ;;
    *) echo "threading must be 'zts' or 'nts', not '$THREADING'"; exit 1 ;;
esac

SRC=$(cd "$SRC" && pwd)
mkdir -p "$(dirname "$DEST")"
DEST=$(cd "$(dirname "$DEST")" && pwd)/$(basename "$DEST")

echo "==> source  $SRC"
echo "==> dest    $DEST"
echo "==> mode    $MODE"
echo "==> jobs    $JOBS"

echo "==> checking build dependencies"
OPENSSL_PREFIX=
if [ "$(uname -s)" = "Darwin" ]; then
    # macOS has no `dpkg` and does not ship oniguruma, openssl headers, or a `.pc` file for
    # sqlite3 — so the check is for the *files configure will look for*, not for package names.
    #
    # **Two providers, because the two macOS machines in use disagree.** MacPorts lives at
    # `/opt/local` and is what the older Intel host has; Homebrew lives at `/opt/homebrew` (arm64)
    # or `/usr/local` (x64) and is what GitHub's `macos-26` / `macos-15-intel` runners ship. Earlier
    # this script assumed MacPorts and failed on a runner that had only Homebrew — the opposite
    # failure would be just as easy, so the provider is detected rather than assumed.
    #
    # **The PATH line is load-bearing.** `ssh` runs a non-login shell, so a machine with MacPorts
    # installed reports `command -v port` as nothing. Measured: without it this script says
    # "missing pkg-config (install the Command Line Tools)" on a host that has pkg-config.
    PATH="/opt/local/bin:/opt/local/sbin:$PATH"
    export PATH
    BREW_PREFIX=
    if command -v brew >/dev/null 2>&1; then
        BREW_PREFIX=$(brew --prefix)
    elif [ -x /opt/homebrew/bin/brew ]; then
        BREW_PREFIX=/opt/homebrew
    elif [ -x /usr/local/bin/brew ]; then
        BREW_PREFIX=/usr/local
    fi
    missing=()
    if [ -x /opt/local/bin/port ]; then
        PROVIDER=macports
        for f in /opt/local/include/oniguruma.h \
                 /opt/local/lib/libonig.dylib \
                 /opt/local/libexec/openssl3/include/openssl/ssl.h \
                 /opt/local/lib/pkgconfig/sqlite3.pc \
                 /opt/local/libexec/openssl3/lib/pkgconfig/openssl.pc \
                 /opt/local/bin/pkg-config; do
            [ -e "$f" ] || missing+=("$f")
        done
        [ ${#missing[@]} -eq 0 ] || command -v xml2-config >/dev/null || missing+=("libxml2 (xml2-config)")
        if [ ${#missing[@]} -gt 0 ]; then
            printf 'missing: %s\n' "${missing[@]}"
            echo "install with: sudo /opt/local/bin/port install pkgconfig oniguruma6 openssl3 sqlite3"
            exit 1
        fi
        # macOS ships no `.pc` files of its own, and `openssl3` keeps its under `libexec`.
        export PKG_CONFIG_PATH="/opt/local/libexec/openssl3/lib/pkgconfig:/opt/local/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
        OPENSSL_PREFIX="=/opt/local/libexec/openssl3"
    elif [ -n "$BREW_PREFIX" ]; then
        PROVIDER=homebrew
        # Homebrew puts every keg-only formula's `.pc` under `opt/<formula>/lib/pkgconfig` because
        # the unversioned `lib/` is not on the global search path; oniguruma is not keg-only and
        # lands in `lib/pkgconfig`. `pkgconf` is the formula's name for pkg-config, and its
        # `pkg-config` symlink is in the same prefix.
        PATH="$BREW_PREFIX/bin:$BREW_PREFIX/opt/pkgconf/bin:$PATH"
        export PATH
        for f in "$BREW_PREFIX/include/oniguruma.h" \
                 "$BREW_PREFIX/lib/pkgconfig/oniguruma.pc" \
                 "$BREW_PREFIX/opt/openssl@3/include/openssl/ssl.h" \
                 "$BREW_PREFIX/opt/openssl@3/lib/pkgconfig/openssl.pc" \
                 "$BREW_PREFIX/opt/sqlite/lib/pkgconfig/sqlite3.pc" \
                 "$BREW_PREFIX/opt/zlib/lib/pkgconfig/zlib.pc"; do
            [ -e "$f" ] || missing+=("$f")
        done
        if [ ${#missing[@]} -gt 0 ]; then
            printf 'missing: %s\n' "${missing[@]}"
            echo "install with: brew install oniguruma openssl@3 sqlite zlib pkgconf"
            exit 1
        fi
        export PKG_CONFIG_PATH="$BREW_PREFIX/opt/openssl@3/lib/pkgconfig:$BREW_PREFIX/opt/sqlite/lib/pkgconfig:$BREW_PREFIX/opt/zlib/lib/pkgconfig:$BREW_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
        OPENSSL_PREFIX="=$BREW_PREFIX/opt/openssl@3"
    else
        echo "no macOS package provider found: install Homebrew (https://brew.sh) or MacPorts"
        exit 1
    fi
    echo "    provider: $PROVIDER (${BREW_PREFIX:-/opt/local})"
    for cmd in cc make pkg-config; do
        command -v "$cmd" >/dev/null || { echo "missing $cmd (install the Command Line Tools)"; exit 1; }
    done
else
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
fi

# **Optimise the engine the way ePHPm's static build is compiled (`-O3 -fno-plt -fno-semantic-interposition`).**
# PHP's `configure` defaults to `-g -O2`, and on GCC that leaves real per-request cost on the table:
# measured on the benchmark rig, `/items-fast` (one PDO open, two queries, a Clarity template render)
# 931 -> 900 µs CPU/request and `/echo` 224 -> 216 µs, with a pure `htmlspecialchars` loop going
# 11.2 -> 8.0 ms (against ePHPm's own `-O3` engine at 8.2 ms). The gap was never in the host or the
# lifecycle: `php_escape_html_entities_ex` in the `-O2` engine kept `get_next_char` out-of-line and
# called `memcpy@plt` in its inner loop, while a `-O3` build inlines both. The two interposition
# flags are the second half: `-O2` with them measured 915 µs (vs 931 default), `-O3` with them 900.
# A statically linked engine (ePHPm) is compiled this way, and a shared engine that is not is
# compared against a cheaper opponent.
#
# Both interposition flags are ELF/GCC spellings and are only meaningful for a PIC shared object;
# Darwin keeps PHP's defaults. Other compilers keep them too, and a caller's own `CFLAGS` wins.
#
# Set before `configure` rather than passed to `make`: `configure` bakes the environment's `CFLAGS`
# into the Makefile it generates, and a command-line assignment would not survive the
# `CFLAGS = $(CFLAGS_CLEAN)` indirection the generated rules use.
if [ "$(uname -s)" != "Darwin" ]; then
    # The whole banner, captured rather than piped into `grep -q`: `grep` exits at its first match and
    # the producer dies of SIGPIPE, which `set -o pipefail` turns into a failed test. GCC prints
    # "Free Software Foundation" on its second line.
    cc_banner=$("${CC:-cc}" --version 2>/dev/null || true)
    case "$cc_banner" in
        *"Free Software Foundation"*|*clang*|*Clang*)
            : "${CFLAGS:=-O3 -fno-plt -fno-semantic-interposition}"
            export CFLAGS
            ;;
    esac
fi

# `--disable-all` keeps the engine small and the build short; everything the host
# needs to serve a request is enabled explicitly.
cd "$SRC"
echo "==> configuring ($THREADING, $MODE embed)"
echo "    cflags:  ${CFLAGS:-<PHP configure default>}"
# `--enable-zts` and `--disable-zts` are not two settings of one binary: they change the ABI every
# extension is compiled against. Saying it explicitly, rather than relying on the configure
# default, is what makes the pair nameable and the result assertable below.
ZTS_FLAG=--enable-zts
if [ "$THREADING" = "nts" ]; then
    ZTS_FLAG=--disable-zts
fi
./configure \
    --enable-embed="$MODE" \
    "$ZTS_FLAG" \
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
    --with-openssl${OPENSSL_PREFIX} \
    --with-zlib \
    > "$DEST.configure.log" 2>&1 || { echo "configure failed:"; tail -30 "$DEST.configure.log"; exit 1; }

if [ "$THREADING" = "zts" ]; then
    if ! grep -q '^#define ZTS 1' main/php_config.h; then
        echo "configure did not produce a ZTS engine (main/php_config.h has no '#define ZTS 1')"
        exit 1
    fi
else
    # `/* #undef ZTS */` is how autoheader records a disabled option, and the shim's NTS build
    # depends on this exact state: `ZEND_TLS` is plain `static` only when `ZTS` is undefined, and
    # every TSRM call is compiled out with it.
    if grep -q '^#define ZTS 1' main/php_config.h; then
        echo "configure produced a ZTS engine in an NTS build (--disable-zts was ignored)"
        exit 1
    fi
fi

echo "==> building"

# **Bind the shared engine's own calls to its own definitions (`-Wl,-Bsymbolic-functions`).**
# An embed engine built with `--enable-embed=shared` is a PIC DSO, and without this every
# intra-engine call to a PHP symbol still goes through the PLT, where a host or extension could
# interpose it. That is not hypothetical: `execute_ex` alone had 157 PLT calls (`_emalloc`,
# `_efree`, `zend_hash_find_known_hash`, `rc_dtor_func`, ...), and binding them locally measured
# 157 -> 1 and moved `/echo` 46.6k -> 50.2k, `/items-fast` 12.1k -> 12.4k, `/t.php` 101k -> 105k
# rps. A statically linked engine (ePHPm, php-fpm) has no PLT to pay for, which is the whole
# reason its loop was faster on the same engine sources.
#
# Passed as `LDFLAGS`, not `EXTRA_LDFLAGS`: the Makefile sets `EXTRA_LDFLAGS = -avoid-version
# -module` and libtool turns that into the `libphp.so` SONAME. Overriding `EXTRA_LDFLAGS` drops
# `-avoid-version` and renames the library to `libphp.so.0`; `LDFLAGS` is already in the link
# line and carries no Makefile default, so it adds our flag without perturbing the soname.
# ELF-only: Mach-O's ld64 has no `-Bsymbolic-functions`.
LINK_LDFLAGS=
if [ "$(uname -s)" != "Darwin" ]; then
    LINK_LDFLAGS="-Wl,-Bsymbolic-functions"
fi
make -j"$JOBS" LDFLAGS="$LINK_LDFLAGS" > "$DEST.make.log" 2>&1 \
    || { echo "build failed:"; tail -40 "$DEST.make.log"; exit 1; }

echo "==> assembling $DEST"
rm -rf "$DEST"
mkdir -p "$DEST/lib" "$DEST/include"
# `make install` honours INSTALL_ROOT, which is what puts the headers somewhere
# they can be copied from without touching /usr/local.
make install INSTALL_ROOT="$DEST.stage" > "$DEST.install.log" 2>&1 \
    || { echo "install failed:"; tail -20 "$DEST.install.log"; exit 1; }
cp -r "$DEST.stage/usr/local/include/php/." "$DEST/include/"
cp "$DEST.stage/usr/local/lib/libphp."* "$DEST/lib/" 2>/dev/null || true
# **The flags this engine was built with, written beside it.** A cached SDK is keyed by PHP
# version alone (`ci.yml`/`php-engine.yml` reuse one until a file it needs is missing), so an
# engine built by an older `build-php-sdk.sh` would otherwise be served forever: with PHP's
# default `-g -O2` instead of the `-O3 -fno-plt -fno-semantic-interposition` above. The file is
# the cache's proof that the optimisation is in the binary, and a build that left it at PHP's
# default says so rather than pretending.
printf '%s\n' "${CFLAGS:-<default>}" > "$DEST/build-cflags"
# **OPcache is a shared extension on PHP 8.3 and 8.4** (`ext/opcache/config.m4` sets
# `ext_shared=yes` unconditionally), so the engine does not contain it and it has to ship beside
# the engine for the shim to load with `zend_extension=`. PHP 8.5 makes it builtin and produces no
# `opcache.so` at all, so its absence there is correct rather than a failure; the glob keeps this
# working for both. Looked for in `modules/` first because that is where `make` puts it before
# `make install`, and in the staged extension directory second because a build that skips the
# modules directory still installs it there.
OPCACHE_SRC=
for candidate in "$SRC/modules/opcache."* "$DEST.stage"/usr/local/lib/php/extensions/*/opcache.*; do
    # An unmatched glob stays literal, so `[ -f ]` is what decides — a `ls` in a pipe would return
    # 2 under `set -o pipefail` on a tree with no `modules/` directory (PHP 8.5) and abort the
    # script at the assignment.
    if [ -f "$candidate" ]; then
        OPCACHE_SRC=$candidate
        break
    fi
done
if [ -n "$OPCACHE_SRC" ]; then
    cp "$OPCACHE_SRC" "$DEST/lib/"
fi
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

# OPcache is external on 8.3/8.4 and builtin on 8.5. Assert which of the two this SDK is, rather
# than letting a missing shared extension through: without it the shim loads no accelerator and
# every request recompiles its script, which is a performance failure nobody sees as an error.
php_version=$(sed -n 's/^#define PHP_VERSION "\(.*\)".*/\1/p' "$DEST/include/main/php_version.h" | head -1)
php_major=${php_version%%.*}
php_rest=${php_version#*.}
php_minor=${php_rest%%.*}
if [ "$php_major" -eq 8 ] && [ "$php_minor" -lt 5 ]; then
    if [ ! -f "$DEST/lib/opcache.so" ]; then
        echo "PHP $php_version builds OPcache as a shared extension, and $DEST/lib/opcache.so is missing"
        echo "  (looked in $SRC/modules/opcache.so and the staged extensions directory)"
        exit 1
    fi
    echo "    opcache: $DEST/lib/opcache.so (shared, as PHP $php_version requires)"
else
    echo "    opcache: builtin in PHP $php_version"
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
# Capturing the table once removes the pipe entirely, and is also what keeps the dynamic table from being
# dropped: the dynamic table is what `dlsym` sees, the full table is what a static archive has.
#
# **Three separate Darwin differences, and each one turns a check into a false negative rather than an
# error.** Measured on an Intel Mac with the 8.5.13 engine:
#
#   1. `nm -D` rejects Mach-O: "File format has no dynamic symbol table". GNU's `-D` means "dynamic
#      symbol table"; Darwin's `nm` has no such flag and `-g` is the equivalent (external symbols).
#   2. Mach-O prefixes every C symbol with an underscore, so a pattern anchored at ` php_embed_init$`
#      cannot match `_php_embed_init`.
#   3. There is no `readelf`, so the SONAME check silently took its "no SONAME" warning branch.
#
# So the tool and the prefix are chosen once, here, and the checks below are written against the
# *table* rather than against one platform's tool.
case "$(uname -s)" in
    Darwin)
        # Darwin's `-g` lists external symbols; the underscore is part of the name.
        SYMBOL_PREFIX="_"
        nm_external() { nm -g "$1" 2>/dev/null; }
        # Mach-O's install_name is the SONAME equivalent, printed by `otool -D`.
        soname_of() { otool -D "$1" 2>/dev/null | sed -n '2p'; }
        ;;
    *)
        SYMBOL_PREFIX=""
        dynamic_symbols_all() { nm -D --defined-only "$1" 2>/dev/null; }
        nm_external() { nm --defined-only "$1" 2>/dev/null; }
        soname_of() {
            readelf -d "$1" 2>/dev/null | sed -n 's/.*SONAME.*\[\(.*\)\].*/\1/p'
        }
        ;;
esac

DYNAMIC_SYMBOLS=
FULL_SYMBOLS=
dynamic_symbols() {
    if [ -z "$DYNAMIC_SYMBOLS" ]; then
        if [ "$(uname -s)" = "Darwin" ]; then
            DYNAMIC_SYMBOLS=$(nm_external "$ENGINE")
        else
            DYNAMIC_SYMBOLS=$(dynamic_symbols_all "$ENGINE")
        fi
    fi
    printf '%s\n' "$DYNAMIC_SYMBOLS"
}
full_symbols() {
    if [ -z "$FULL_SYMBOLS" ]; then
        FULL_SYMBOLS=$(nm_external "$ENGINE")
    fi
    printf '%s\n' "$FULL_SYMBOLS"
}

# A symbol's presence is asked as "is this exact name in the table", with the platform's prefix
# accounted for in one place. `match` is a capture, never a pipeline condition: `|| true` covers "no
# match", and reading the whole table means nothing upstream can be killed early.
#
# `has_symbol_ci` is the case-tolerant form, for a thread-local: nm reports one with a lower-case
# type letter and no address of its own, and matching on case would miss the `B`/`D` that proves it.
has_symbol() {
    local name="$1"
    local table
    if [ "$MODE" = "shared" ]; then
        table=$(dynamic_symbols)
    else
        table=$(full_symbols)
    fi
    printf '%s\n' "$table" | grep -E " ${SYMBOL_PREFIX}${name}\$" || true
}

has_symbol_ci() {
    local name="$1"
    local table
    if [ "$MODE" = "shared" ]; then
        table=$(dynamic_symbols)
    else
        table=$(full_symbols)
    fi
    printf '%s\n' "$table" | grep -iE " ${SYMBOL_PREFIX}${name}\$" || true
}

for symbol in php_embed_init php_embed_shutdown; do
    if [ -z "$(has_symbol "$symbol")" ]; then
        echo "missing embed symbol ${SYMBOL_PREFIX}${symbol} in $ENGINE"
        # Name the platform's tool in the message: "nm -D found nothing" and "nm -g found nothing" send
        # a reader to different places, and the first is a tool that does not support the file.
        echo "  (searched the $( [ "$MODE" = shared ] && echo dynamic || echo full ) symbol table with: $( [ "$(uname -s)" = Darwin ] && echo 'nm -g' || echo nm ))"
        exit 1
    fi
done

if [ "$MODE" = "shared" ]; then
    if [ "$THREADING" = "zts" ]; then
        if [ -z "$(has_symbol tsrm_get_ls_cache)" ]; then
            echo "warning: $ENGINE does not export tsrm_get_ls_cache; is this really shared?"
        fi
    fi
    # What the module needs, checked here so a broken SDK fails at build time
    # rather than at an operator's first extension load. A module is a cdylib and
    # exports only its own ABI, so the engine must be a dependency it can name.
    #
    # Captured rather than piped for the same reason as the symbol checks above: this reads a few dozen
    # lines today, but the pattern is only safe while the producer's output fits one pipe buffer, and a
    # future `readelf` flag that prints more would turn it into the same silent false negative.
    soname=$(soname_of "$ENGINE")
    case "$soname" in
        '') case "$(uname -s)" in
                Darwin) echo "warning: $ENGINE has no install_name; the module's @loader_path rpath cannot find it" ;;
                *) echo "warning: $ENGINE has no SONAME; the module's NEEDED entry would name a path" ;;
            esac ;;
        *) ;;
    esac
else
    # A static archive must define the TSRM cache itself, which is exactly what
    # makes ZEND_ENABLE_STATIC_TSRMLS_CACHE correct for this linkage. It is a
    # thread-local variable, so nm reports it with a lower-case letter and no
    # address of its own; matching on case here would miss the B that proves it.
    if [ -z "$(has_symbol_ci _tsrm_ls_cache)" ]; then
        echo "warning: $ENGINE does not define _tsrm_ls_cache; the static-cache define would be wrong"
    fi
fi

echo "==> done"
echo "    headers: $DEST/include/main/php.h"
echo "    engine:  $ENGINE ($(du -h "$ENGINE" | cut -f1))"
echo "    threads: $THREADING"
echo "verify with: cargo run -p volucer-php-sdk --example inspect -- $DEST"
if [ "$THREADING" = "nts" ]; then
    echo "note: this is a single-threaded engine; it serves the host binary, not the module"
    echo "build the NTS host with: PHP_SDK_PATH=$DEST cargo build -p volucer-php-ffi --features host --bin volucer-php-host"
fi
if [ "$MODE" = "shared" ]; then
    echo "build the loadable module with: PHP_SDK_PATH=$DEST cargo build -p volucer-php-module"
    echo "prove it end to end with:       PHP_SDK_PATH=$DEST cargo run -p volucer-php-module --example direct_load"
else
    echo "build the FFI tests with:       PHP_SDK_PATH=$DEST cargo test -p volucer-php-ffi"
    echo "note: this static SDK cannot back volucer-php-module; see the header."
fi
