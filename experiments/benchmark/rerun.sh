#!/usr/bin/env bash
# Re-run the matched-capacity sweep against the CURRENT code.
#
# This is sweep.sh with two differences, both deliberate:
#
#   * it measures the plugin checkout's freshly built module and the freshly built volucer, rather
#     than the artefacts from the 2026-12-12 run, so Volucer's clone removal is actually in the
#     binary being measured;
#   * it prints each binary's commit and timestamp first, so a run can never again be reported
#     against code it did not measure.
#
# Everything else -- matched N, interleaved rounds, warm-up discarded, the generator on the sibling
# host, physical-core pinning, the stray-process refusal -- is sweep.sh's, unchanged, because those
# choices are the ones the published table's mistakes taught.
set -uo pipefail
B="$HOME/vbench"

# **`CLIENT_SSH` is what puts the generator on the other host.** Without this file `lib.sh` falls
# back to `CLIENT_SSH=""` and `client_url` builds `http://127.0.0.1:<port>` â€” which `wrk` then runs
# *on this host*, where the server is bound to `192.168.9.138`. Measured symptom: every cell is 0
# and every `wrk` output says `unable to connect to 127.0.0.1:18933`, which is easy to misread as a
# slow arm. Sourcing the environment is therefore a precondition, not a convenience.
# shellcheck disable=SC1091
[ -f "$HOME/bench-env.sh" ] && . "$HOME/bench-env.sh"

COMP_SRC="$HOME/volucer-competition/benchmarks/languages/scripts"
. "$COMP_SRC/lib.sh" 2>/dev/null || { echo "FATAL: cannot source $COMP_SRC/lib.sh" >&2; exit 1; }
. "$B/lib.sh"

[ -n "${CLIENT_SSH:-}" ] || {
    echo "FATAL: CLIENT_SSH is empty, so the generator would run on the server host and every rate" >&2
    echo "       would read 0. Source \$HOME/bench-env.sh or set CLIENT_SSH=root@192.168.9.139." >&2
    exit 1
}
echo "generator: ${CLIENT_SSH} targeting ${CLIENT_TARGET_HOST}"

VOLUCER="$HOME/volucer/target/release/volucer"
EPHPM="$HOME/ephpm-dist/ephpm"
PHP="$(command -v php)"
SDK="$HOME/phpbuild/sdk-8.5.13"
export LD_LIBRARY_PATH="$SDK/lib:${LD_LIBRARY_PATH:-}"
APP="$B/app"
BIND="192.168.9.138"
MODULE="$HOME/volucer-php-plugin/target/release/libvolucer_php.so"
mkdir -p "$B/log" "$B/conf"

N="${N:-8}"
CONC="${CONC:-32,128}"
ROUNDS="${ROUNDS:-3}"
DUR="${DUR:-10s}"
WARMUP="${WARMUP:-3s}"
THREADS="${THREADS:-4}"
ARMS="${ARMS:-ephpm-pr,ephpm-worker,volucer-pr,volucer-worker}"
OUT="${OUT:-$B/results.rerun.N$N.tsv}"

P_EPHPM_PR=18931
P_EPHPM_W=18932
P_VOL_PR=18933

for f in "$VOLUCER" "$EPHPM" "$MODULE" "$SDK/lib/libphp.so"; do
    [ -e "$f" ] || { echo "FATAL: missing $f" >&2; exit 1; }
done
echo "volucer: $(cd "$HOME/volucer" && git log --oneline -1)"
echo "plugin:  $(cd "$HOME/volucer-php-plugin" && git log --oneline -1)"
echo "module:  $(ls -l --time-style=+%F_%T "$MODULE" | awk '{print $6}')"
echo "engine:  $("$PHP" -v 2>/dev/null | head -1)"

printf 'arm\tN\tconc\tround\trps\tp50_ms\tp99_ms\tcores\tnon2xx\n' >"$OUT"

ephpm_conf() { # path, mode, port, entry
    {
        printf '[server]\nlisten = "%s:%s"\ndocument_root = "%s"\nindex_files = ["%s"]\n' "$BIND" "$3" "$APP" "$4"
        printf '[php]\nmode = "%s"\nconcurrency = %s\nopcache_jit = "function"\nopcache_jit_buffer_size = 64\nmemory_limit = "512M"\n' "$2" "$N"
        [ "$2" = worker ] && printf '\n[php.worker]\nscript = "%s"\n' "$4"
    } >"$1"
}

start_arm() {
    PORT=0; URL="/text"
    case "$1" in
    ephpm-pr)
        ephpm_conf "$B/conf/m-pr.toml" per_request "$P_EPHPM_PR" per_request.php
        PORT=$P_EPHPM_PR; URL="/per_request.php"
        taskset -c "$SERVER_CPUS" "$EPHPM" serve -l "$BIND:$PORT" -c "$B/conf/m-pr.toml" >>"$B/log/m.$1.log" 2>&1 &
        ROOTS+=("$!")
        ;;
    ephpm-worker)
        ephpm_conf "$B/conf/m-w.toml" worker "$P_EPHPM_W" ephpm_worker.php
        PORT=$P_EPHPM_W; URL="/text"
        taskset -c "$SERVER_CPUS" "$EPHPM" serve -l "$BIND:$PORT" -c "$B/conf/m-w.toml" >>"$B/log/m.$1.log" 2>&1 &
        ROOTS+=("$!")
        ;;
    volucer-pr)
        {
            printf '[server]\nhttp = "%s:%s"\ndefault_backend = "app"\ndocument_root = "%s"\nmax_connections = 0\nfront_controller = "per_request.php"\n' "$BIND" "$P_VOL_PR" "$APP"
            printf '\n[server.static_files]\nenabled = false\n\n[backends.app]\nkind = "embedded_language"\nmodule = "%s"\nrequest_timeout_ms = 30000\nlanes = %s\n' "$MODULE" "$N"
            printf '\nini = """\nopcache.enable=1\nopcache.memory_consumption=512\nopcache.interned_strings_buffer=32\nopcache.max_accelerated_files=20000\nopcache.validate_timestamps=0\nopcache.jit=function\nopcache.jit_buffer_size=64M\n"""\n'
        } >"$B/conf/m-vpr.toml"
        PORT=$P_VOL_PR; URL="/per_request.php"
        taskset -c "$SERVER_CPUS" "$VOLUCER" serve -c "$B/conf/m-vpr.toml" >>"$B/log/m.$1.log" 2>&1 &
        ROOTS+=("$!")
        ;;
    volucer-worker)
        {
            printf '[server]\nhttp = "%s:%s"\ndefault_backend = "app"\ndocument_root = "%s"\nmax_connections = 0\n' "$BIND" "$P_VOL_PR" "$APP"
            printf '\n[server.static_files]\nenabled = false\n\n[backends.app]\nkind = "embedded_language"\nmodule = "%s"\nrequest_timeout_ms = 30000\nlanes = %s\nmode = "worker"\nentrypoint = "%s/worker.php"\n' "$MODULE" "$N" "$APP"
            printf '\nini = """\nopcache.enable=1\nopcache.memory_consumption=512\nopcache.interned_strings_buffer=32\nopcache.max_accelerated_files=20000\nopcache.validate_timestamps=0\nopcache.jit=function\nopcache.jit_buffer_size=64M\n"""\n'
        } >"$B/conf/m-vw.toml"
        PORT=$P_VOL_PR; URL="/text"
        taskset -c "$SERVER_CPUS" "$VOLUCER" serve -c "$B/conf/m-vw.toml" >>"$B/log/m.$1.log" 2>&1 &
        ROOTS+=("$!")
        ;;
    *) echo "FATAL: unknown arm $1" >&2; return 1 ;;
    esac
}

measure() {
    local arm="$1" round="$2" conc="$3"
    local out="$B/log/m.$arm.$round.$conc.txt"
    local peaks="$B/log/mcpu.$arm.$round.$conc.tsv"
    local rps p50 p99 non2xx cores ticks hz
    run_wrk "$out" "$PORT" "$URL" "$WARMUP" "$conc" "$THREADS"
    cpu_watch_start "$peaks" "${ROOTS[@]}"
    run_wrk "$out" "$PORT" "$URL" "$DUR" "$conc" "$THREADS" --latency
    cpu_watch_stop
    read -r rps p50 p99 <<<"$(LC_ALL=C awk '
        /^Requests\/sec:/ { rps=$2; gsub(/,/,"",rps) }
        $1 == "50%" { p50=$2 } $1 == "99%" { p99=$2 }
        END { printf "%s %s %s\n", (rps==""?0:rps), ms(p50), ms(p99) }
        function ms(v){ if(v=="")return 0; if(v~/us$/){sub(/us$/,"",v);return v/1000} if(v~/ms$/){sub(/ms$/,"",v);return v} if(v~/s$/){sub(/s$/,"",v);return v*1000} sub(/[a-zA-Z]+$/,"",v); return v }' "$out")"
    non2xx="$(LC_ALL=C awk '/^  Non-2xx or 3xx responses:/ { s += $NF } END { print s+0 }' "$out")"
    hz="$(getconf CLK_TCK)"; ticks="$(ticks_used "$peaks")"
    cores="$(LC_ALL=C awk -v t="$ticks" -v hz="$hz" -v d="$(duration_seconds "$DUR")" 'BEGIN{printf "%.2f",(d>0?t/hz/d:0)}')"
    # **A zero is never a measurement.** The two ways to get one here -- a generator on the wrong
    # host, and an arm that died between the readiness probe and the run -- both produce a row that
    # reads like a catastrophically slow arm rather than like a harness fault. Refuse the row and
    # say which, because a zero in a rate column has already cost this project one wrong table.
    if [ "${rps:-0}" = "0" ] || [ "${rps:-0}" = "0.00" ]; then
        printf '  %-16s N=%-3s c=%-4s r=%s REFUSED: no rate (harness fault, not an arm result)\n' "$arm" "$N" "$conc" "$round"
        head -2 "$out" | sed 's/^/      /'
        return 1
    fi
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$arm" "$N" "$conc" "$round" "$rps" "$p50" "$p99" "$cores" "$non2xx" >>"$OUT"
    printf '  %-16s N=%-3s c=%-4s r=%s rps=%-9s p50=%-6s p99=%-6s cores=%s n2xx=%s\n' "$arm" "$N" "$conc" "$round" "$rps" "$p50" "$p99" "$cores" "$non2xx"
}

wait_ready() { local port="$1" path="$2" i code; for i in $(seq 1 240); do code="$(curl -s -o /dev/null -w '%{http_code}' --max-time 2 "http://$BIND:$port$path" 2>/dev/null)"; [ "$code" = "200" ] && return 0; sleep 0.25; done; return 1; }

trap 'stop_all' EXIT INT TERM

# Refuse to run beside a stray server: one leaked process moved every number by ~40% and read as
# arm variance. This is the harness's own check, kept because it is the cheapest guard here.
strays="$(ps -eo pid=,comm= | LC_ALL=C awk '$2=="volucer" || $2=="ephpm" || $2=="wrk" { print $1 }' | while read -r p; do [ -n "$p" ] || continue; case " $(cat /proc/$p/cmdline 2>/dev/null | tr "\0" " ") " in *"$B/conf/"*) ;; *) printf "%s " "$p" ;; esac; done)"
if [ -n "$strays" ]; then echo "FATAL: foreign processes: $strays" >&2; exit 1; fi
for p in $(ps -eo pid=,comm= | LC_ALL=C awk '$2=="volucer" || $2=="ephpm" || $2=="wrk" {print $1}'); do case " $(cat /proc/$p/cmdline 2>/dev/null | tr "\0" " ") " in *"$B/conf/"*) kill -9 "$p" 2>/dev/null ;; esac; done
sleep 1

echo "server $(hostname) nproc=$(nproc) pinned=$SERVER_CPUS  N=$N conc=$CONC rounds=$ROUNDS"
IFS=',' read -r -a list <<<"$ARMS"
for round in $(seq 1 "$ROUNDS"); do
  for arm in "${list[@]}"; do
    echo "== $arm (round $round) N=$N =="
    stop_all; PORT=0
    start_arm "$arm" || continue
    if ! wait_ready "$PORT" "$URL"; then echo "  FAILED to start"; tail -n 10 "$B/log/m.$arm.log"; stop_all; continue; fi
    for conc in ${CONC//,/ }; do measure "$arm" "$round" "$conc"; done
    stop_all
  done
done
echo "== $OUT =="
cat "$OUT"
