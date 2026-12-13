#!/usr/bin/env bash
# Find a staged PHP SDK that can back a loadable module on Linux: it must have both headers
# and a *shared* engine (a static engine cannot, see crates/volucer-php-module/build.rs:62).
set -u
for d in /home/christian/*/ ; do
    [ -f "$d/include/main/php.h" ] || continue
    if [ -f "$d/lib/libphp.so" ]; then
        echo "SHARED $d"
    else
        echo "static $d"
    fi
done
echo "--- volucer-bench php-8.5 contents"
ls /home/christian/volucer-bench/php-8.5/ 2>/dev/null
