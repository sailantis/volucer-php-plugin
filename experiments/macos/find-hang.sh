#!/usr/bin/env bash
# Which engine.rs case hangs on macOS? Run each under a watchdog and report.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
BIN=$1
cd ~/volucer-php-plugin || exit 1

for name in $( "$BIN" --list 2>/dev/null | sed -n 's/^\([a-z_]*\): test$/\1/p' ); do
    printf '%-70s ' "$name"
    # macOS has no `timeout`; perl's alarm is always present and needs no install.
    perl -e '
        my $pid = fork();
        if ($pid == 0) { exec(@ARGV); exit 127 }
        $SIG{ALRM} = sub { kill "KILL", $pid; waitpid($pid, 0); print "HUNG\n"; exit 3 };
        alarm 25;
        waitpid($pid, 0);
        alarm 0;
        my $rc = $? >> 8;
        print $rc == 0 ? "ok\n" : "FAIL(rc=$rc)\n";
        exit 0;
    ' "$BIN" --exact "$name" --nocapture 2>/dev/null
done
