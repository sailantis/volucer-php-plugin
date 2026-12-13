#!/usr/bin/env bash
# What did the Darwin build actually produce? Every answer here is an input to the port.
PATH="/opt/local/bin:$PATH"
SRC="$HOME/php-src/php-8.5.13"
cd "$SRC" || exit 1

echo "== the engine"
ENGINE=$(ls libs/libphp.* 2>/dev/null | head -1)
echo "ENGINE=$ENGINE"
file "$ENGINE"
echo "size: $(du -h "$ENGINE" | cut -f1)"

echo
echo "== install_name / SONAME equivalent"
otool -D "$ENGINE"
echo "-- dependencies:"
otool -L "$ENGINE" | head -20

echo
echo "== nm -D on the engine (does the script's dynamic_symbols work?)"
nm -D --defined-only "$ENGINE" 2>&1 | head -3
echo "exit: $?"

echo
echo "== nm -gU (the Mach-O way)"
nm -gU "$ENGINE" 2>/dev/null | grep -E '_php_embed_(init|shutdown)$|_tsrm_get_ls_cache$' | head

echo
echo "== what make install would place"
grep -n 'INSTALL_ROOT' install-pear-nozlib.phar 2>/dev/null | head -1
ls -la libs/ 2>/dev/null | head

echo
echo "== headers built?"
ls main/php.h Zend/zend.h TSRM/TSRM.h 2>&1 | head
ls Zend/zend_config.h main/php_config.h 2>&1

echo
echo "== ZTS?"
grep -m1 '^#define ZTS' main/php_config.h

echo
echo "== does the engine link cleanly and export what an extension needs?"
nm -gU "$ENGINE" 2>/dev/null | grep -cE '_emalloc$|_zend_hash_add$'
