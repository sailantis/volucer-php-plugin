#!/usr/bin/env bash
# Re-sync the tree and report what is actually there, so a probe never tests a stale copy.
cd ~/volucer-php-plugin || exit 1
tar -xzf /tmp/vpsrc.tar.gz -C .
echo "shim release_all:   $(grep -c 'vphp_deadline_release_all();' crates/volucer-php-ffi/shim/volucer_php.c)"
echo "shim instrumented:  $(grep -c 'phase("' crates/volucer-php-ffi/shim/volucer_php.c)"
echo "shim sabotage:      $(grep -c 'zend_set_timeout(info->timeout_seconds' crates/volucer-php-ffi/shim/volucer_php.c)"
echo "test malloc_check:  $(grep -c 'malloc_check_env' crates/volucer-php-module/tests/restart.rs)"
echo "test serve_timed:   $(grep -c 'serve_timed' crates/volucer-php-module/tests/restart.rs)"
