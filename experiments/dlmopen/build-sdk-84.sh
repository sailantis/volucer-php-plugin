#!/usr/bin/env bash
# Fetch and build PHP 8.4.24 as a shared ZTS embed engine, for the dlmopen experiment.
#
# This is deliberately a *different* version from the 8.5.13 engine the primary paths use: the whole
# question is whether two engines that disagree about ZEND_MODULE_API_NO can coexist in one process,
# and two copies of the same build could not answer it.
set -euo pipefail

VERSION=8.4.24
SRC=$HOME/php-$VERSION
DEST=$HOME/php-sdk-$VERSION/php
TARBALL=$HOME/Downloads/php-$VERSION.tar.gz

if [ ! -d "$SRC" ]; then
    if [ ! -f "$TARBALL" ]; then
        echo "==> downloading $VERSION"
        curl -fsSL -o "$TARBALL" "https://www.php.net/distributions/php-$VERSION.tar.gz"
    fi
    echo "==> unpacking"
    tar -xzf "$TARBALL" -C "$HOME"
fi

if [ -f "$DEST/lib/libphp.so" ]; then
    echo "==> $DEST already has libphp.so"
else
    "$(dirname "$0")/../../scripts/build-php-sdk.sh" "$SRC" "$DEST" shared
fi

echo "==> $DEST"
grep -m1 '^#define ZTS 1' "$DEST/include/main/php_config.h"
grep -m1 'ZEND_MODULE_API_NO' "$DEST/include/Zend/zend_modules.h"
ls -la "$DEST/lib/libphp.so"
