#!/usr/bin/env bash
# Which HashTable is read after free on the second startup?
#
# lldb cannot attach here ("cannot get permission to debug processes"), and /cores is empty
# because the core limit is clamped. But the abort happens *in this process*, so a SIGABRT
# handler can print the stack itself with backtrace(3) -- no debugger, no core file.
SDK=${SDK:-$HOME/php-sdk-test}
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=$HERE/repro-abort-stack.c

cc -O0 -g -o /tmp/abortstack "$SRC" \
    -I"$SDK/include" -I"$SDK/include/main" -I"$SDK/include/Zend" \
    -I"$SDK/include/TSRM" -I"$SDK/include/sapi" -DZTS=1 \
    -L"$SDK/lib" -lphp -Wl,-rpath,"$SDK/lib" || exit 1

cat > /tmp/repro-script.php <<'PHP'
<?php
$m = [];
for ($i = 0; $i < 200; $i++) { $m["k$i"] = str_repeat("x", 32); }
PHP

MallocScribble=1 MallocErrorAbort=1 /tmp/abortstack /tmp/repro-script.php 2>&1 | tail -45
