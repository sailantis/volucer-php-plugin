#!/usr/bin/env bash
# Under the test harness the mismatched-extension child dies abnormally; by hand it exits 0.
# One candidate: `Engine::set_ini_entries` runs INI lines through PHP's parser *before* any engine
# exists, and `extension_dir`/`extension` are PHP_INI_SYSTEM -- but `max_execution_time` is not.
# If the parser runs the INI handlers, a `max_execution_time` line would arm a process-wide timer
# from a thread whose EG() is not a request, and it would fire during the next start().
#
# So: run the child with the SAME scenario but give it an ini that also sets max_execution_time,
# and with one that does not. If the second is fine and the first is killed, the timer is the cause.
export PHP_SDK_PATH="$HOME/php-sdk-test"
cd ~/volucer-php-plugin || exit 1
BIN=target/release/deps/diagnostics-a3745989e2d3d49e
EXTDIR=target/release/build/volucer-php-module-cc0382e48d6f1eb3/out

echo "== what OUT_DIR the binary baked in"
strings "$BIN" | grep -m2 'volucer-php-module.*out' || echo "  (not found)"

echo
echo "== scenario: loaded_extension (a working extension, no refusal)"
VOLUCER_DIAGNOSTICS_SCENARIO=loaded_extension \
VOLUCER_DIAG_EXT_DIR="$EXTDIR" VOLUCER_DIAG_EXT_NAME=volucer_probe \
  "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1
echo "exit=$?"

echo
echo "== scenario: report (two engines, start-stop-start)"
VOLUCER_DIAGNOSTICS_SCENARIO=report \
  "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1
echo "exit=$?"

echo
echo "== scenario: request_log (one timeout: Some(10) request)"
VOLUCER_DIAGNOSTICS_SCENARIO=request_log \
  "$BIN" --exact the_child_runs_one_scenario --nocapture --test-threads=1
echo "exit=$?"
