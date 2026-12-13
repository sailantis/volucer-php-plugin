#!/usr/bin/env bash
# What did MacPorts actually install, and can pkg-config see it?
PATH="/opt/local/bin:/opt/local/sbin:$PATH"
set -u

echo "== openssl3 payload"
port -q contents openssl3 | grep -E 'ssl\.h$|libssl|\.pc$' | head -20

echo
echo "== pkg-config paths"
echo "PKG_CONFIG_PATH=${PKG_CONFIG_PATH:-<unset>}"
pkg-config --variable pc_path pkg-config

echo
echo "== .pc files mentioning ssl/onig"
ls /opt/local/lib/pkgconfig/ 2>/dev/null | head -30
echo "---"
ls /opt/local/lib/pkgconfig/ 2>/dev/null | grep -E 'ssl|onig|crypto'
