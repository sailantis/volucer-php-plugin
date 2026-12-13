#!/usr/bin/env bash
# Does the restart test actually catch a missing tsrm_shutdown()?
#
# The fix for the macOS restart use-after-free was one call at the end of vphp_engine_stop():
# tsrm_shutdown(). Without it TSRM keeps zend_new_thread_end_handler registered, and the second
# php_module_startup() runs zend_copy_ini_directives() against registered_zend_ini_directives,
# which the first php_module_shutdown() freed.
#
# Sabotage: delete the call and confirm the test goes red. A guard that cannot fail is not a guard.
#
# Note the `rm -rf target/release/build/volucer-php-ffi-*` step. `touch`ing the shim is NOT enough:
# cc does not track the generated headers the shim includes, and during this investigation a
# `.c` edit plus `touch` left a stale artifact, so the test passed against the old code. Removing
# the build-script output directory is the only reliable invalidation, and `nm` is the check.
set -u
export PATH="$HOME/.cargo/bin:/opt/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export PHP_SDK_PATH="${PHP_SDK_PATH:-$HOME/php-sdk-test}"
export VOLUCER_REQUIRE_PHP=1
cd "${VPP:-$HOME/vpp}" || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c
MODULE=target/release/libvolucer_php.dylib

cp "$SHIM" /tmp/vphp.orig
restore() {
    cp /tmp/vphp.orig "$SHIM"
    rm -rf target/release/build/volucer-php-ffi-*
    cargo build --release -p volucer-php-module >/dev/null 2>&1
}
trap restore EXIT

# The call sits inside `#ifdef ZTS ... #endif`, so match the whole block.
perl -0pi -e 's/^#ifdef ZTS\n    tsrm_shutdown\(\);\n#endif\n//m' "$SHIM"
if grep -q '^    tsrm_shutdown();' "$SHIM"; then
    echo "SABOTAGE DID NOT APPLY"
    exit 1
fi
echo "== sabotage: vphp_engine_stop() no longer calls tsrm_shutdown()"

rm -rf target/release/build/volucer-php-ffi-*
if ! cargo build --release -p volucer-php-module > /tmp/sab-tsrm-build.log 2>&1; then
    echo "BUILD FAILED"
    tail -20 /tmp/sab-tsrm-build.log
    exit 1
fi
# Prove the artifact really lost the symbol, rather than assuming the build did what was asked.
if nm -u "$MODULE" | grep -q tsrm_shutdown; then
    echo "STALE ARTIFACT: the dylib still references tsrm_shutdown -- the sabotage is not in effect"
    exit 1
fi
echo "== confirmed: no tsrm_shutdown in $MODULE"

echo "== restart test, under sabotage (it must FAIL)"
if cargo test --release -p volucer-php-module --test restart -- --test-threads=1 > /tmp/sab-tsrm-test.log 2>&1; then
    echo "=> PASSED -- the test does not catch a missing tsrm_shutdown(); it is not a guard"
    exit 1
fi
grep -E 'Possible integer overflow|killed by signal|must both complete' /tmp/sab-tsrm-test.log | head -3
echo "=> FAILED as it must"

restore
trap - EXIT
echo
echo "== restored, the same test passes without the allocator instrumentation"
if cargo test --release -p volucer-php-module --test restart 2>&1 | grep -E '^test result'; then
    echo "=> PASSED"
else
    echo "=> STILL FAILING AFTER RESTORE"
    exit 1
fi
