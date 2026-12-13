#!/usr/bin/env bash
# Does PHP's own embed API survive init/shutdown/init? No Volucer code involved.
#
# One clean run tells you little -- if the defect is a use-after-free it may pass by luck.
# MallocScribble fills freed blocks with 0x55 and MallocErrorAbort turns the first bad read
# into a named abort, which is the difference between "it crashed" and "it read this size".
SDK=${SDK:-$HOME/php-sdk-test}
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=$HERE/repro-embed-restart.c

cc -O1 -g -o /tmp/repro-embed "$SRC" \
    -I"$SDK/include" -I"$SDK/include/main" -I"$SDK/include/Zend" \
    -I"$SDK/include/TSRM" -I"$SDK/include/sapi" -DZTS=1 \
    -L"$SDK/lib" -lphp -Wl,-rpath,"$SDK/lib" || exit 1

cat > /tmp/repro-script.php <<'PHP'
<?php
$m = [];
for ($i = 0; $i < 200; $i++) { $m["k$i"] = str_repeat("x", 32); }
echo "served " . count($m) . " keys\n";
PHP

echo "== plain (no allocator instrumentation)"
/tmp/repro-embed /tmp/repro-script.php 2>&1 | tail -20
echo "exit=$?"

echo
echo "== MallocScribble"
MallocScribble=1 MallocErrorAbort=1 /tmp/repro-embed /tmp/repro-script.php 2>&1 | tail -25
echo "exit=$?"
