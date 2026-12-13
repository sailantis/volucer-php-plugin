#!/usr/bin/env bash
# Which of the flags this repo passes on Linux does ld64 actually accept?
# Run before porting, so each answer is measured rather than recalled.
set -u
cd /tmp || exit 1

cat > probe.c <<'EOF'
int exported_fn(void) { return 7; }
int main(void) { return exported_fn(); }
EOF

echo "== -Wl,--export-dynamic (the GNU spelling the repo uses)"
clang -o probe-gnu probe.c -Wl,--export-dynamic 2>&1 | head -3 && \
    echo "   accepted" || echo "   REJECTED"

echo
echo "== -Wl,-export_dynamic (the Darwin spelling)"
if clang -o probe-darwin probe.c -Wl,-export_dynamic 2>&1 | head -5; then
    echo "   accepted"
else
    echo "   REJECTED"
fi

echo
echo "== -shared to build a loadable bundle"
clang -shared -o probe-shared.so probe.c 2>&1 | head -3 && echo "   accepted" || echo "   REJECTED"
echo "== -bundle -undefined dynamic_lookup"
clang -bundle -undefined dynamic_lookup -o probe-bundle.so probe.c 2>&1 | head -3 && echo "   accepted" || echo "   REJECTED"

echo
echo "== what -shared produced"
file probe-shared.so 2>/dev/null
echo "== what -bundle produced"
file probe-bundle.so 2>/dev/null

echo
echo "== -ldl -lm -lpthread -lonig -lssl -lcrypto -lsqlite3 -lz resolvable from the SDK?"
for l in dl m pthread z sqlite3; do
    printf '   -l%-10s ' "$l"
    echo 'int main(void){return 0;}' > t.c
    if clang -o t.out t.c -l"$l" 2>/dev/null; then echo ok; else echo FAIL; fi
done
printf '   -l%-10s ' onig
if clang -o t.out t.c -L/opt/local/lib -lonig 2>/dev/null; then echo ok; else echo FAIL; fi
printf '   -l%-10s ' ssl
if clang -o t.out t.c -L/opt/local/lib/openssl-3 -lssl -lcrypto 2>/dev/null; then echo ok; else echo FAIL; fi
