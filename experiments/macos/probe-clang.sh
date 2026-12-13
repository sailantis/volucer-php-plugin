#!/usr/bin/env bash
# Does Apple clang accept the flags the shim's build script passes unconditionally?
cd /tmp || exit 1
printf 'int main(void){return 0;}\n' > s.c

echo "== -std=gnu17 -D_GNU_SOURCE"
if clang -std=gnu17 -D_GNU_SOURCE -o s.out s.c 2>&1; then echo "   accepted"; else echo "   REJECTED"; fi

echo "== PHP header smoke: compile a TU that includes php.h and calls SG()"
SDK=$HOME/php-sdk-test
if [ -d "$SDK/include" ]; then
    cat > php_probe.c <<'EOF'
#include <php.h>
#include <php_embed.h>
#include <SAPI.h>
int probe(void) {
    sapi_module_struct *m = &sapi_module;
    (void)m;
    return 0;
}
EOF
    for std in gnu17 gnu11; do
        printf '   %-8s ' "$std"
        if clang -std=$std -D_GNU_SOURCE -DZTS=1 \
            -I"$SDK/include" -I"$SDK/include/main" -I"$SDK/include/Zend" \
            -I"$SDK/include/TSRM" -I"$SDK/include/sapi" \
            -c php_probe.c -o php_probe.o 2>&1 | head -5; then
            echo "ok"
        else
            echo "FAIL"
        fi
    done
else
    echo "   no SDK at $SDK yet"
fi
