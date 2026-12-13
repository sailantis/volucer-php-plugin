#!/usr/bin/env bash
# Fetch and unpack the PHP source the Mac build will use. Idempotent.
set -euo pipefail
VERSION=${1:-8.5.13}
ROOT=${PHP_SRC_ROOT:-$HOME/php-src}
TARBALL="php-$VERSION.tar.xz"

mkdir -p "$ROOT"
cd "$ROOT"
if [ -f "php-$VERSION/configure" ]; then
    echo "source already unpacked at $ROOT/php-$VERSION"
    exit 0
fi

if [ ! -f "$TARBALL" ]; then
    echo "==> downloading $TARBALL"
    # -L: php.net redirects to a mirror. -f: a 404 is an error rather than an HTML file that
    # `tar` rejects with a message about an unrecognised format.
    curl -fL --retry 3 --progress-bar \
        "https://www.php.net/distributions/$TARBALL" -o "$TARBALL"
fi

echo "==> verifying the tarball is an xz archive before unpacking"
tar -tJf "$TARBALL" > /dev/null || { echo "$TARBALL is not readable as xz"; exit 1; }

echo "==> unpacking"
tar -xJf "$TARBALL"
test -f "php-$VERSION/configure" || { echo "unpacked but no configure"; exit 1; }
echo "==> source at $ROOT/php-$VERSION"
