#!/usr/bin/env bash
# Sabotage the macOS timeout fix and confirm the two regression tests catch it.
#
# A regression test that has only ever been seen passing is not evidence. This restores the
# pre-fix behaviour -- PHP's own zend_set_timeout(), i.e. process-wide setitimer on Darwin --
# while LEAVING the monitor in place, rebuilds, and runs the two tests that must notice.
#
# Run on the Mac:  sh sabotage-timeout.sh
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
REPO=$HOME/volucer-php-plugin
SHIM=$REPO/crates/volucer-php-ffi/shim/volucer_php.c
cd "$REPO" || exit 1

cp "$SHIM" /tmp/volucer_php.c.orig
restore() { cp /tmp/volucer_php.c.orig "$SHIM"; touch "$SHIM"; }
trap restore EXIT
trap 'restore; exit 130' INT TERM

# Replace the disarm with an arming of PHP's process-wide timer. Exactly one occurrence.
perl -0pi -e 's/(        vphp_disarm_php_timer\(\);\n        vphp_arm_deadline\(info->timeout_seconds\);)/        zend_try { zend_set_timeout(info->timeout_seconds, 1); } zend_end_try();\n        vphp_arm_deadline(info->timeout_seconds);/' "$SHIM"

if ! grep -q 'zend_set_timeout(info->timeout_seconds' "$SHIM"; then
    echo "SABOTAGE DID NOT APPLY -- the test below proves nothing"
    exit 1
fi
echo "== sabotage applied: vphp_request_begin arms PHP's process-wide timer again"

# Rebuild, and fail loudly: a sabotage that never compiled leaves the fixed binary on disk, and
# running that reports "PASSED", which reads exactly like a test that cannot catch the defect.
touch "$SHIM"
if ! cargo build --tests --release > /tmp/sabotage-build.log 2>&1; then
    echo "SABOTAGE DID NOT COMPILE -- the test below would prove nothing"
    tail -20 /tmp/sabotage-build.log
    exit 1
fi
echo "binary: $(ls -la target/release/deps/engine-* | head -1)"

run_one() {
    echo
    echo "=============== $1"
    # `setsid` + killing the whole group: killing only cargo leaves the test binary orphaned at
    # 100%+ CPU, still holding the pipe open, so `ssh` never returns and the run looks like a
    # deadlock. Measured exactly that on the first version of this script.
    perl -e '
        use POSIX qw(setsid);
        my $pid = fork();
        if ($pid == 0) { setsid(); exec(@ARGV); exit 127 }
        my $kill_group = sub { kill "KILL", -$pid; kill "KILL", $pid; waitpid($pid, 0); };
        $SIG{ALRM} = sub { $kill_group->(); print "=> HUNG (the deadline was cancelled)\n"; exit 0 };
        alarm 60;
        waitpid($pid, 0);
        alarm 0;
        my $rc = $? >> 8;
        my $sig = $? & 127;
        # The binary may outlive cargo even on a crash; make sure nothing is left behind.
        kill "KILL", -$pid;
        print "=> ", ($rc == 0 ? "PASSED (the test does not catch this)" : "FAILED as it must"), " rc=$rc sig=$sig\n";
    ' cargo test -p volucer-php-ffi --release --test engine -- --exact "$1" --nocapture 2>&1 \
        | grep -E 'running [0-9]+ test|Maximum execution|panicked|test result|=> '
    pkill -9 -f 'release/deps/engine-' 2>/dev/null
}

run_one a_deadline_fires_while_other_requests_are_running
run_one a_timeout_is_delivered_only_to_the_request_that_armed_it

restore
trap - EXIT INT TERM
echo
echo "restored: $(grep -c 'vphp_arm_deadline(info->timeout_seconds)' "$SHIM") arm, $(grep -c 'zend_set_timeout(info->timeout_seconds' "$SHIM") sabotage"

echo
echo "== with the fix in place, the whole file passes"
cargo test -p volucer-php-ffi --release --test engine 2>&1 | tail -5
