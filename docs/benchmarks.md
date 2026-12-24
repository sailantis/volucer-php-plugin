# Benchmarks and measurement notes

These measurements are workload- and host-specific; use the methodology notes before comparing results.

## What the direct path costs, measured

The premise of this module is that removing the transport hop makes a request cheaper. The first two
measurements on a dedicated host said it made the request **slower**. The third says it makes it
faster, and the difference between them is a bug in Volucer's dispatch path rather than anything this
module does.

### What the wrong answer was

12-core Xeon with a dedicated 8-core load generator on a separate machine, interleaved rounds,
warm-up discarded, the same page and the same PHP 8.5.13 build in every arm:

| | rps @c=32 | rps @c=64 | rps @c=128 | p50 @c=64 |
|---|---:|---:|---:|---:|
| ePHPm `per_request`, nothing in front | 81,412 | 84,060 | 83,448 | 0.72 ms |
| → ePHPm through `upstream` (one hop) | 39,268 | 45,635 | 50,609 | 1.32 ms |
| → this module (no hop) | 37,239 | 37,609 | 37,951 | 1.68 ms |

This was read as "deleting the socket made the request slower". **It was Volucer's
`request_relayed_async` missing an arm for `embedded_language`**, so an embedded request fell through
to the blocking dispatch and parked a `tokio` runtime thread for its whole duration.

The measurement that exposed it needed no code: vary only `[server] threads`, leave `lanes` at 6.

| `[server] threads` | 2 | 4 | 8 | 12 |
|---|---:|---:|---:|---:|
| rps, before the fix | 9,258 | 16,024 | 24,744 | 27,501 |
| rps, after the fix | 34,498 | 32,860 | 30,840 | 31,676 |

A backend that answers asynchronously cannot care how many runtime threads exist. Throughput almost
exactly proportional to that number *is* the bug.

### The corrected measurement, and the two settings that matter

Same rig, same page, same build, Volucer's dispatch fix as the only variable:

| | rps @c=32 | rps @c=64 | rps @c=128 | p50 @c=64 |
|---|---:|---:|---:|---:|
| ePHPm `per_request`, nothing in front | 42,207 | 45,694 | 45,620 | 1.27 ms |
| → ePHPm through `upstream` (one hop) | 25,656 | 31,344 | 32,954 | 1.93 ms |
| → this module, defaults | **29,418** | **31,931** | **32,655** | 1.87 ms |

That alone put this module ahead of the hop it removes. **But the defaults are not what this module
should be run at**, and both settings that matter are off out of the box:

**OPcache.** It is compiled into the SDK we build — `accel_activate` is present in `libphp.so` — but
nothing enables it, so every request recompiled and re-executed its script from source. On 8.5,
where OPcache is builtin, enabling it is a matter of configuration; on 8.3 and 8.4 it is a *shared
extension*, so there is also a `zend_extension` line to load (the shim arranges that — see "PHP 8.3
and 8.4" above). The profile made it obvious:

| | rps @c=128 | `execute_ex` in the profile |
|---|---:|---|
| no `ini` | 37,057 | **9.40%** — the single largest entry |
| OPcache + JIT | **38,513** | **absent** |

`execute_ex` is the PHP VM's interpreter loop. Its presence at 9.4% and its disappearance is the
difference between interpreting the script and running compiled code. Worth ~5% on the page measured
here; more on a heavier application, because there is more code to compile. `validate_timestamps=0`
belongs to the same recommendation: with it on, every request still `stat`s the file it is about to
serve.

**Lanes.** More is monotonically worse. With OPcache on, on a 6-core pin:

| lanes | rps @c=32 | rps @c=128 |
|---|---:|---:|
| 4 | **35,938** | **38,536** |
| 6 | 31,022 | 35,236 |
| 8 | 30,696 | 34,085 |
| 12 | 30,764 | 33,769 |

A lane is not the only thing running — the front-end's runtime threads share the same cores — and each
lane carries an interpreter's per-request memory arenas. Half the usable core count is the measured
recommendation.

```toml
[backends.app]
kind = "embedded_language"
module = "/opt/volucer/plugins/php-8.5/volucer_php.so"
lanes = 4
request_timeout_ms = 30000
ini = """
opcache.enable=1
opcache.memory_consumption=512
opcache.interned_strings_buffer=32
opcache.max_accelerated_files=20000
opcache.validate_timestamps=0
opcache.jit=function
opcache.jit_buffer_size=64M
"""
```

Volucer's `check` warns about both, so a deployment that leaves them off is told what it is paying.

### Where that leaves it

Interleaved against ePHPm `per_request` on the same host, three rounds, same session:

| | ePHPm | this module | ratio |
|---|---:|---:|---:|
| c=32 | 42,947 | 36,991 | 0.86 |
| c=128 | 44,145 | 38,571 | 0.87 |
| p99 @c=32 | 2.56 ms | **1.41 ms** | 0.55 |

29.3k to 37.0k at c=32 is a 26% gain from configuration alone, and p99 at c=32 is 45% lower than
ePHPm's. The remaining ~13% is per-request PHP work plus Volucer's dispatch — the profile now has the
same shape as ePHPm's, which is the evidence that it is a difference in volume rather than a missing
mechanism.

### Worker mode closes the gap, and it is a mode rather than a transport

Everything above measures `per_request`: a complete PHP request lifecycle for every HTTP request, so
the application's bootstrap is paid once per request. `mode = "worker"` boots the entrypoint **once
per lane** inside one resident request and loops over requests instead - the `mod_php` shape applied
to a framework.

The numbers below are the same rig, the same application, the same PHP 8.5.13 build, `wrk` 10s,
interleaved, three rounds each, re-run on 2026-12-13 against Volucer `e01282f` and module
`0952779`. Every row is the mean of its three rounds; round-to-round spread was 0.4–5.9%:

| | N | c=32 | c=128 | p50 @c=128 | p99 @c=32 |
|---|---:|---:|---:|---:|---:|
| ePHPm `per_request` | 8 | 43,334 | 43,995 | 2.83 ms | 2.53 ms |
| ePHPm `worker` | 8 | 90,543 | 104,648 | 1.16 ms | 1.18 ms |
| this module, `per_request` | 8 | 30,435 | 34,417 | 3.60 ms | 2.12 ms |
| **this module, `worker`** | 8 | **97,067** | **118,474** | **1.06 ms** | **0.58 ms** |
| ePHPm `per_request` | 12 | 41,799 | 45,371 | 2.69 ms | 2.45 ms |
| ePHPm `worker` | 12 | 89,367 | 109,104 | 1.09 ms | 1.31 ms |
| this module, `per_request` | 12 | 30,500 | 33,854 | 3.63 ms | 2.38 ms |
| **this module, `worker`** | 12 | **93,676** | **113,405** | **1.10 ms** | **0.63 ms** |

Concurrency is matched within every row pair, and that is the point: a lane and a thread are both
one concurrent interpreter, so `N` means the same thing on both sides.

**Worker mode beats `per_request` in both stacks at every concurrency measured.** ePHPm gains 2.1x
and 2.4x from the mode; this module gains 3.2x and 3.4x. That is the only ordering that is
physically allowed, because a resident worker does strictly less work per request.

Worker to worker: **1.05x–1.13x at N=8** and **1.04x–1.05x at N=12** — ahead at both concurrencies
and both lane counts, where the previous run had this module behind at c=32. p99 at c=32 is less
than half ePHPm's (0.58 ms against 2.53 ms) on less CPU (4.98 cores against 5.64). `per_request` to
`per_request` is 0.70x–0.78x, which is the real size of the remaining gap.

### What changed since the previous run, and what did not

Two things were different on paper — Volucer gained the `request`-by-value hand-in (`e01282f`), and
the module gained the `tsrm_shutdown()` fix — so the natural reading is that they explain the
`worker` improvement. **Measured, they do not, and saying so is the point of this note.**

The published table's `worker` row at N=8/c=32 was 83,673. Re-running the *exact* configuration that
produced it — Volucer `v0.9.0` from a detached worktree, the old module at
`vbench/pkg/worker/volucer_php.so` — measured **97,800** in three rounds. Every other combination
measured the same: new host with old module 97,700, old host with new module 97,500. The
hand-in change is worth **nothing measurable on this workload**, and the module fix is a correctness
fix with no throughput effect.

So the 83,673 was a low reading, not a slower build. The most likely cause is environmental drift on
this host — it has 38 days of uptime, and the published note already records that "the same ePHPm
build answered 83k one day and 45k another". That is why ePHPm's own `worker` arm, which nothing
touched, reproduced within 0.7% while this module's did not: **a control that agrees and a treatment
that does not is a reason to distrust the treatment's history, not to credit the change.**

A 5-round confirmation at N=8/c=32 was run for the same reason, and it held: this module
95,059–99,756, ePHPm 88,637–90,647.

### The table this replaced, and why it was wrong

An earlier version of this table showed ePHPm's `per_request` at 124,103 / 225,080, beating its own
`worker` arm. Two independent errors:

- **The arms ran different concurrency** - worker arms at 4, `per_request` arms at 12. At an
  unmatched N the ordering says only which arm was given more interpreters.
- **A request count was read as a rate.** `wrk` prints both: `225,061 requests in 10.02s` beside
  `Requests/sec: 22452.85`. The 225,080 cell was the first number; its rate was ~22k. No run on this
  rig exceeded 110k on the framework page in any arm.

The tell should have been the shape, not the digits: at matched concurrency a `per_request` arm
outrunning a `worker` arm is a contradiction to investigate, not a result to explain.

### What worker mode requires of an application

A resident request is not reset for you. `php_request_shutdown()` is what clears the SAPI output,
headers, status, output buffers and the error high-water mark; this mode never calls it between
requests, so the module performs that reset itself at the top of every iteration. The conformance
suite asserts it: a `Set-Cookie` from request 1 does not appear on request 2, and a `404` from
request 2 does not become request 3's status.

What nothing can reset is the application's own state - that is what the mode exists to keep. An
object that accumulates request data on a resident instance will leak it into the next request, which
is why Volucer's `check` prints `per-request reset: no (application-scoped worker)`.

### The module is fast; the numbers say so directly

Called from C — no HTTP, no Volucer, one engine with one pre-attached thread per lane — it does
**256,045 rps at 3.91 µs per request** across six lanes (71.9k at one, 125.6k at two, 236.7k at four).
A `per_request` PHP request through this ABI costs about four microseconds. The interpreter was never
the cost on the Volucer path either: 0.19 µs of user CPU per request.

### One contribution this module does make

Arming the per-request deadline used to cost ~3%: 38.5k with `request_timeout_ms` against 39.1k
without, at c=128 — the shim was writing a shared INI entry under a mutex (`g_ini_lock`), then
disarming PHP's timer and poking the monitor. On the Linux/FreeBSD ZTS build (PHP's per-thread
POSIX timer) it is now one `timer_settime`: the INI entry is only written when the value changed,
and the monitor is compiled out. The deadline is still arming PHP's timer and the budget is still
enforced; only the mechanism changed. The macOS/Windows monitor path keeps the old cost.

Measured on `volucer-embedded-per-request` (12 lanes, `request_timeout = "30s"`), `/items-fast` c=128:

| build | rps |
|---|---:|
| before (monitor: INI lock + INI write + monitor poke every request) | 12.10k |
| after (PHP's per-thread timer; INI written only when the value changed) | 12.72k |
| no deadline at all (`request_timeout` under 1 s, which truncates to 0) | 12.73k |

### Bind the shared engine's own calls to itself

`scripts/build-php-sdk.sh` links a `shared` Unix build with `-Wl,-Bsymbolic-functions`. An embed
engine built with `--enable-embed=shared` is a PIC DSO, and without that every intra-engine call to
a PHP symbol still goes through the PLT, where a host or a loaded extension could interpose it.
`execute_ex` alone had 157 PLT calls (`_emalloc`, `_efree`, `zend_hash_find_known_hash`,
`rc_dtor_func`, …); binding them locally took that to 1 and moved `/echo` 46.6k -> 50.2k,
`/items-fast` 12.1k -> 12.4k, `/t.php` 101k -> 105k rps. A statically linked engine (ePHPm, php-fpm)
has no PLT to pay for, which is the reason its loop was faster on the same engine sources. The flag
is passed as `LDFLAGS`, not `EXTRA_LDFLAGS`: the latter carries `-avoid-version`, which is what gives
`libphp.so` its SONAME, and overriding it renames the library to `libphp.so.0`.

### SQLite memory statistics, off

The shim calls `sqlite3_config(SQLITE_CONFIG_MEMSTATUS, 0)` before `php_module_startup()`
(`vphp_tune_sqlite` in `volucer_php.c`; the outcome is `Engine::sqlite_memstatus_result`). `pdo_sqlite`
runs on an SQLite built with its stock `SQLITE_DEFAULT_MEMSTATUS=1`, so every `sqlite3_malloc()`/
`sqlite3_free()` takes one process-wide mutex (`SQLITE_MUTEX_STATIC_MEM`) to update the memory
statistics. Under php-fpm or the NTS prefork arm each worker is a process and that mutex is never
contended; in one ZTS process every lane shares it and a query that allocates a few hundred times
serialises on it.

Measured on this module's `embedded_language` arm, 12 lanes, one SQLite-backed page (`/items-fast`):

| | rps @c=384 |
|---|---:|
| `volucer-embedded-per-request` (statistics on, before this) | 7,554 |
| `volucer-embedded-per-request` (statistics off) | 12,200 |
| `volucer-embedded-prefork-per-request` (NTS, a process per worker) | 12,126 |
| ePHPm `per_request` (turns them off in its own wrapper) | 13,027 |

The `/echo` route, which touches no SQLite, was unchanged by the setting (48k either way), which is
what makes it a SQLite matter rather than a request-path one. The call only works before SQLite
initializes — it returns `SQLITE_MISUSE` afterwards — so it is made once, before any `MINIT`; a
second engine start in the same process keeps the earlier success. Nothing PHP exposes reads the
statistics (`sqlite3_memory_used()` would report 0 and `sqlite3_soft_heap_limit64()` would stop
being enforced; neither extension calls them). It is compiled only into a build whose engine has
SQLite inside it; the Windows shared builds load `pdo_sqlite.dll` with its own SQLite, where the
tuning does not apply and `sqlite_memstatus_result` stays `-1`. `sqlite_memory_statistics_are_disabled_at_startup`
in `tests/engine.rs` pins the effect.

### What is left

What remains on this path is one thread hand-off (the lane) and the answer being rendered into a CGI
buffer and re-parsed by `volucer_fcgi::parse_response`, which is deliberate: the parser owns the "a
bare `Location` means 302" rule. That round trip is now the next candidate, and it is no longer
competing with a parked thread — but it should be measured rather than assumed, because this page
has already been wrong once by assuming where the cost was.

The remaining gap to ePHPm's 245,013 rps is a **mode**, not a transport: that number is ePHPm's
worker mode, with a resident application per lane, and this module now has that mode — measured
above, and ahead of ePHPm's `worker` at every concurrency and lane count tested (1.04x–1.13x).
Against its `per_request`, this module is 0.70x–0.78x, and the rest of the distance to ePHPm's
absolute number is the difference between a bare origin and a server with a front end in front of
it, not the transport.

### How to measure it without repeating the mistakes

Each rule cost a wrong answer:

- **Vary the front-end's thread count before blaming a backend.** If an arm's rate tracks
  `[server] threads` while its own concurrency limit is fixed, it is parking a thread it should be
  yielding. Four runs, one variable, no code.
- **Compare only within one session.** The same ePHPm build answered 83k one day and 45k another.
  This one cost a second table: re-running the 2026-12-12 configuration unchanged moved this
  module's `worker` row from 83,673 to 97,800, while ePHPm's untouched arms reproduced within 0.7%.
  A change that is followed by a gain is not thereby the cause of it.
- **A zero is a harness fault, never an arm result.** Two ways to get one here: the generator on the
  wrong host, and an arm that died before the run. `rerun.sh` now refuses to write the row and names
  the reason, because a zero in a rate column reads like a catastrophically slow arm and has already
  cost this project one wrong table.
- **Source the environment before believing a number.** Without `CLIENT_SSH` the generator runs on
  the *server* host and `wrk` reports `unable to connect to 127.0.0.1:<port>` — the server is bound to
  the LAN address. Every cell was 0 and the log looked like a config error.
- **An empty log is not a passing log.** The worker arm silently rebooted its lane 1.7 million times
  because the benchmark app's `bootstrap.php` could not `require` its sibling checkout; the rate was
  0 and the cause was one missing directory. Reading the first lines of the arm's own log, rather
  than only the summary line, is what found it.
- **Name the binary explicitly.** A harness default is overridden by any exported variable.
- **The generator must be a separate host.** A co-located `wrk` caps near 70k on a 12-thread box and
  every arm then reads the same number.
- **Bind the server to the LAN address and probe it at the same address the generator uses.** A
  harness waiting on `127.0.0.1` while the arm listens on `eth0` reports "failed to start" for a
  server whose log says it is ready — that cost an hour here.
- **Pin by physical core.** `0-7` on a 6-core-with-SMT machine is four cores, not eight.
- **Refuse to run beside a stray server.** One leaked process moved every number by ~40% and read as
  arm variance.
- **Discard the first round.** It was 30–60% low on every arm.
- **Keep an origin *behind* Volucer on loopback**, or you add a network round trip to the hop under
  test.
- **Match the concurrency, and write `N` in the table.** A lane and a thread are both one concurrent
  interpreter, so the arms must run the same count. Comparing worker arms at 4 against
  `per_request` arms at 12 reports which arm was given more interpreters, not which mode is faster.
- **Read `Requests/sec`, not the request count.** `wrk` prints both on adjacent lines, differing by
  the run duration: `225,061 requests in 10.02s` beside `Requests/sec: 22452.85`. A count in a rate
  column produced a 225,080 cell whose real rate was ~22k, and it survived three rounds because it
  was the only number that contradicted the model. If one cell disagrees with the physics of the
  mode, suspect the cell.

The harness is at `~/vbench` on the benchmark host (the 12-core `azera-competition`) and drives
ePHPm, Volucer, the module and `wrk`; the generator is the sibling host `192.168.9.139`. It is
outside this repository, but [`experiments/benchmark/rerun.sh`](../experiments/benchmark/rerun.sh) is
the run script kept here, because the three ways this sweep can silently produce zeros — no
`CLIENT_SSH`, a `bootstrap.php` that cannot find its sibling checkout, an arm that dies before its
first request — are all in it, guarded and commented.
