#!/usr/bin/env bash
# The macOS hang is not any single case: every case passes alone. It appears when the binary runs
# its tests concurrently, which is the default. Reproduce it, and vary the thread count to see
# whether it is a deadlock (needs two threads) or a per-process resource limit.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
BIN=$1
cd ~/volucer-php-plugin || exit 1

run_with_watchdog() {
    local threads=$1
    local limit=$2
    printf '%-28s ' "test-threads=$threads"
    perl -e '
        my ($bin, $threads, $limit) = @ARGV[0..2];
        my $pid = fork();
        if ($pid == 0) {
            exec($bin, "--test-threads=$threads") or exit 127;
        }
        $SIG{ALRM} = sub { kill "KILL", $pid; waitpid($pid, 0); print "HUNG (${limit}s)\n"; exit 3 };
        alarm $limit;
        waitpid($pid, 0);
        alarm 0;
        my $rc = $? >> 8;
        print $rc == 0 ? "ok\n" : "FAIL(rc=$rc)\n";
        exit 0;
    ' "$BIN" "$threads" "$limit"
}

run_with_watchdog 1 180
run_with_watchdog 2 90
run_with_watchdog 8 90
