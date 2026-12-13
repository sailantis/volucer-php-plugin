#!/usr/bin/env bash
# Which timeout mechanism did the engine get? This decides how a request timeout behaves on macOS.
SDK=${1:-$HOME/php-sdk-test}
echo "== macOS SDK"
for f in "$SDK/include/main/php_config.h"; do
    grep -n 'ZEND_MAX_EXECUTION_TIMERS' "$f" || echo "  (not defined in $f)"
done
echo
echo "== the Linux SDK on this host, for comparison"
grep -n 'ZEND_MAX_EXECUTION_TIMERS' "$HOME/php-sdk-8.5.13/include/main/php_config.h" 2>/dev/null \
    || echo "  (no Linux SDK on this host)"
echo
echo "== so which implementation is compiled in on macOS?"
grep -n 'ITIMER\|siginterrupt\|zend_max_execution_timer_init' \
    "$HOME/php-src/php-8.5.13/Zend/zend_execute_API.c" | head
echo
echo "== zend_set_timeout on a platform without max-execution timers"
sed -n '/ZEND_API void zend_set_timeout/,/^}/p' "$HOME/php-src/php-8.5.13/Zend/zend_execute_API.c" \
    | grep -n 'ifdef\|ifndef\|else\|endif\|setitimer\|ITIMER' | head -20
