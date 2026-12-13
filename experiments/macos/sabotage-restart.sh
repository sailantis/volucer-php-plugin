#!/usr/bin/env bash
# Does the strengthened restart scenario actually catch the stale-deadline-slot bug?
#
# Sabotage: put back `vphp_deadline_release_all()` NOT being called at stop, which is the defect
# that produced an intermittent crash. If the test still passes, it is not a guard.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
export VOLUCER_REQUIRE_PHP=1
cd ~/volucer-php-plugin || exit 1
SHIM=crates/volucer-php-ffi/shim/volucer_php.c

cp "$SHIM" /tmp/vphp.orig
trap 'cp /tmp/vphp.orig "$SHIM"; touch "$SHIM"' EXIT

perl -0pi -e 's/^    vphp_deadline_release_all\(\);\n//m' "$SHIM"
if grep -q 'vphp_deadline_release_all();' "$SHIM"; then
    echo "SABOTAGE DID NOT APPLY"
    exit 1
fi
echo "== sabotage: stop no longer releases the deadline slots"
touch "$SHIM"
cargo build --tests --release > /tmp/sab-build.log 2>&1 || { echo "BUILD FAILED"; tail -20 /tmp/sab-build.log; exit 1; }

echo "== restart scenarios, under sabotage"
perl -e '
    use POSIX qw(setsid);
    my $pid = fork();
    if ($pid == 0) { setsid(); exec(@ARGV); exit 127 }
    $SIG{ALRM} = sub { kill "KILL", -$pid; kill "KILL", $pid; waitpid($pid,0); print "=> HUNG\n"; exit 0 };
    alarm 90;
    waitpid($pid, 0);
    alarm 0;
    my $rc = $? >> 8; my $sig = $? & 127;
    kill "KILL", -$pid;
    print "=> ", ($rc == 0 && $sig == 0 ? "PASSED (the test does not catch this)" : "FAILED as it must"),
          " rc=$rc sig=$sig\n";
' cargo test -p volucer-php-module --release --test restart -- --nocapture 2>&1 \
    | grep -E 'ROUND|HEALTHY|^test |test result|=> '

cp /tmp/vphp.orig "$SHIM"
touch "$SHIM"
trap - EXIT
echo
echo "== restored, and the same test passes"
cargo test -p volucer-php-module --release --test restart 2>&1 | tail -3
