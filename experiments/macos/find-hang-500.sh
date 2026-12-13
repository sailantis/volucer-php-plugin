#!/usr/bin/env bash
# Run only the three *_500_* engine cases under a watchdog. They were excluded by name from the
# first sweep (that sweep's pattern had no digits) and one of them is the macOS hang.
export PATH="$HOME/.cargo/bin:$PATH"
export PHP_SDK_PATH="$HOME/php-sdk-test"
BIN=$1
cd ~/volucer-php-plugin || exit 1

for name in \
    a_timeout_becomes_a_500_and_is_not_mistaken_for_a_bailout \
    parse_error_is_a_500 \
    uncaught_error_is_a_500_not_a_200
do
    printf '%-62s ' "$name"
    perl -e '
        my $pid = fork();
        if ($pid == 0) { exec(@ARGV); exit 127 }
        $SIG{ALRM} = sub { kill "KILL", $pid; waitpid($pid, 0); print "HUNG (25s)\n"; exit 3 };
        alarm 25;
        waitpid($pid, 0);
        alarm 0;
        my $rc = $? >> 8;
        print $rc == 0 ? "ok\n" : "FAIL(rc=$rc)\n";
        exit 0;
    ' "$BIN" --exact "$name"
done
