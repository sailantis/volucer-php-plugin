#!/usr/bin/env bash
# Compare the two shutdown sequences on the same startup path.
#   notsrm  php_module_shutdown -> sapi_shutdown            (what the Volucer shim does)
#   tsrm    php_module_shutdown -> sapi_shutdown -> tsrm_shutdown   (what php_embed_shutdown does)
SDK=${SDK:-$HOME/php-sdk-test}
HERE=$(cd "$(dirname "$0")" && pwd)

cc -O1 -g -o /tmp/steps "$HERE/repro-shutdown-steps.c" \
    -I"$SDK/include" -I"$SDK/include/main" -I"$SDK/include/Zend" \
    -I"$SDK/include/TSRM" -I"$SDK/include/sapi" -DZTS=1 \
    -L"$SDK/lib" -lphp -Wl,-rpath,"$SDK/lib" || exit 1

cat > /tmp/repro-script.php <<'PHP'
<?php
$m = [];
for ($i = 0; $i < 200; $i++) { $m["k$i"] = str_repeat("x", 32); }
echo "served " . count($m) . " keys\n";
PHP

for mode in notsrm tsrm; do
    echo "--- $mode"
    MallocScribble=1 MallocErrorAbort=1 /tmp/steps /tmp/repro-script.php "$mode" 2>&1 | tail -12
    echo "exit=${PIPESTATUS[0]}"
    echo
done
