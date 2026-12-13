# macOS: what porting this plugin actually required

The plan's remaining item was "macOS with an engine". This is the record of doing it — what was
assumed, what was measured, and what had to change. Host: Intel Mac, macOS 12.7.6 Monterey,
8 cores, 16 GiB, Apple clang 14, MacPorts 2.12 at `/opt/local`, no Homebrew.

The point of the exercise was stated up front: this repository's recurring defect is a
green run that could not have failed. Every claim below was produced by running something on
the Mac, and where a check could pass for the wrong reason the record says how it was sabotaged.

## The toolchain that is not there

`ssh` runs a **non-login** shell, so MacPorts at `/opt/local/bin` is not on `PATH` and
`command -v port` reports nothing even though MacPorts is installed and working. Every script
here sets `PATH` explicitly rather than relying on a login shell — an `ssh`-driven run and a
terminal session otherwise disagree about whether the toolchain exists.

No Homebrew. `scripts/build-php-sdk.sh` assumed Debian throughout.

## Ports required, and the names that differ

| need | Debian package | MacPorts port | note |
| --- | --- | --- | --- |
| mbstring regex | `libonig-dev` | `oniguruma6` | **`oniguruma` is "Port not found"** on MacPorts 2.12; the port is split by ABI |
| OpenSSL | `libssl-dev` | `openssl3` | headers under `libexec/openssl3`, not `include/` |
| `sqlite3.pc` | `libsqlite3-dev` | `sqlite3` | macOS ships `sqlite3.h` in the SDK but **no `.pc` file**, so `--with-pdo-sqlite` fails |
| pkg-config | `pkg-config` | `pkgconfig` | |

Measured failure without `sqlite3`: `configure: error: Package requirements (sqlite3 >= 3.7.17)
were not met: No package 'sqlite3' found`. The header being present is not enough — PHP 8.5 asks
pkg-config for it.

## `nm` and `readelf` do not exist in the form the script used

Three separate breakages, each of which produces a *pass* rather than an error:

1. **`nm -D` rejects Mach-O**: `error: libphp.dylib: File format has no dynamic symbol table`.
2. **No `readelf` at all.** The SONAME check silently became the "no SONAME" warning branch.
3. **Mach-O prefixes C symbols with `_`.** The script matches `" $symbol$"`, which cannot match
   `_php_embed_init`. Combined with (1) producing an empty capture, every symbol check
   *reported the symbol missing* on a real, working engine — or, with the `-D` dropped, would
   report it present for the wrong reason.

This is the same class of defect as the SIGPIPE bug found earlier: the assertion does not fail
loudly, it fails in the direction that makes the artifact look wrong. The port therefore matches
the *table*, not the tool: `nm -g` for both, `_`-prefixed on Darwin, `otool -D` in place of
`readelf`, and the checks are exercised against a real engine and a deliberately-absent symbol.

## Link flags: `--export-dynamic` is rejected by ld64

Measured on this host:

```
$ clang -o probe probe.c -Wl,--export-dynamic
ld: unknown option: --export-dynamic
clang: error: linker command failed with exit code 1
```

The Darwin spelling is `-Wl,-export_dynamic`. `crates/volucer-php-ffi/build.rs` passed the GNU
spelling unconditionally, so **the `volucer-php-ffi` crate could not have linked on macOS at
all** — the static-engine path would have failed at link time with a message naming a linker
option rather than the crate.

A PHP extension on Darwin also needs `-undefined dynamic_lookup` (or an explicit engine on the
link line) because a bundle is allowed to leave Zend symbols unresolved until the host provides
them; ld64 refuses undefined symbols by default. Measured: `-bundle -undefined dynamic_lookup`
links, and `file` confirms `Mach-O 64-bit bundle`.

## What the engine is called, and why that matters

`--enable-embed=shared` on Darwin produces **both** `libs/libphp.dylib` **and**
`libs/libphp.so` — the latter a Mach-O shared library with a `.so` name. The SDK inspector
already accepted either name, so that part needed no change.

Its `install_name` is `@rpath/libphp.dylib`. That is what makes the module crate's
`-Wl,-rpath,@loader_path` (already present, and the correct Darwin spelling) do the right thing:
a module loaded from a plugin package resolves the engine beside itself. On Linux the same line
is `$ORIGIN`.

**But `@loader_path` describes the installed layout, not a build tree.** The first
`direct_load` on this host failed:

```
direct load: FAIL: dlopen(.../target/release/libvolucer_php.dylib): Library not loaded:
'@rpath/libphp.dylib'
  Referenced from: '.../target/release/libvolucer_php.dylib'
  Reason: tried: '.../target/release/libphp.dylib' (no such file), ...
```

The engine is in the SDK at that point, not beside the module — deployment copies it, a build tree
does not. The fix is to **append** the SDK's `lib` directory as a second rpath: the loader tries
`@loader_path` first, so a deployed package still resolves its own copy, and a build tree works
with no `DYLD_LIBRARY_PATH`. The Linux build had the same latent problem and papered over it with
`LD_LIBRARY_PATH` in the CI job; `link_linux_shared` now emits the rpath for the same reason.

## Linking against a *shared* engine needs fewer libraries, not more

Porting `link_unix_system_libs` verbatim failed:

```
error: linking with `cc` failed: exit status: 1
  = note: ld: library not found for -lssl
```

`-lssl -lcrypto -lsqlite3 -lz -lonig` is how the static path resolves PHP's dependencies, and on
Debian those live in the default search path. On macOS they are in MacPorts' `/opt/local/lib` and
`/opt/local/libexec/openssl3/lib`, which ld64 does not search.

The important measurement is that they are **not needed at all** against a shared engine: those
libraries are already named in `libphp.dylib`'s own load commands, so an object calling only Zend
symbols links with `-lphp` alone. Verified by linking a probe with nothing but `-lphp` and reading
`otool -L` — the result names `@rpath/libphp.dylib` and `libSystem`, with no undefined symbol left.
So the macOS shared path links fewer libraries than Linux, and that is a fact about the container
rather than an omission.

## The SDK built here is not relocatable

Engine dependencies are absolute MacPorts paths (`/opt/local/libexec/openssl3/lib/libssl.3.dylib`
and friends), so an SDK built here works only on a host with those ports installed. That is a
packaging fact, recorded rather than solved — the alternative is statically linking OpenSSL into
the engine, which changes what a package ships.

## What `max_execution_time` actually does on macOS — corrected, with a reproducer

The section above says a deadline is "cancelled by any other request" and can be delivered to the
wrong thread. The first half is now measured properly and the second is **not** what the minimal
case shows; the correction matters if any of this is ever reported upstream.

`experiments/macos/repro-zts-timeout.c` is ~200 lines of plain C against the public embed API, with
no shim involved. Thread A asks for a one-second budget and runs `while (1) {}`; thread B serves
ordinary requests, each of which arms its own *five-second* budget — which is what any host that
supports per-request timeouts naturally does, one `zend_set_timeout()` per request.

Identical source, identical PHP 8.5.13, ZTS, both built with `--enable-embed=shared`:

| platform | result |
| --- | --- |
| Linux (glibc 2.39) | `A: timed out after 1000 ms (asked for 1 s)` — 3/3 runs |
| macOS 12.7.6 (Intel) | never fires; the outer 10 s patience alarm kills the process — 3/3 runs |

The mechanism, from PHP's own source rather than from inference:

- `Zend/Zend.m4` forces the feature off outside Linux and FreeBSD:
  `AS_CASE([$host_alias], [*linux*|*freebsd*],, [ZEND_MAX_EXECUTION_TIMERS=no])`. So Darwin
  compiles `zend_execute_API.c`'s `#elif defined(HAVE_SETITIMER)` branch.
- That branch is `setitimer(ITIMER_PROF, …)`: **one timer per process**, not one per thread.
- `php_execute_script()` arms it from the *shared* `INI_INT("max_execution_time")`, so B's request
  overwrites A's countdown, and `php_request_shutdown()` disarms it outright. Last writer wins.

So the honest statement is: **on macOS and Windows a per-request deadline is not per-request — it is
overwritten or cleared by whichever request runs next.** The consequence is a request that runs
until something *else* kills it, which in a server means the outer HTTP deadline, and in this
project meant a test that spun for seventeen minutes.

Two things this correction retracts, both of which I had asserted too strongly:

- **"Delivered to the wrong thread" is not what the minimal reproducer shows.** It is a real hazard
  in principle — `SIGPROF` goes to an arbitrary thread and `zend_timeout_handler()` bails out of
  whatever that thread is executing — and it is why ephpm neuters the timer entirely. But the clean
  two-thread case here does not exhibit it, so it should not be claimed as measured.
- **My first version of the reproducer was broken**, and I reported its output before noticing. It
  used `zend_eval_string` (so `php_execute_script()`'s re-arm never ran) and detected the timeout
  with an outer `zend_catch`, which never fires because `php_execute_script_ex()` wraps its own body
  in `zend_try`/`zend_catch`. It printed "finished without timing out" on *both* platforms, which
  should have been the tell. Detection is `PG(last_error_message)` now, which is what php-fpm and
  any real host reads, and is per-thread.

### What ephpm does, and why it corroborates this

`ephpm` ships macOS and Windows builds and reached the same conclusion independently. Its
`crates/ephpm-php/build.rs` parses `php_config.h` for `#define ZEND_MAX_EXECUTION_TIMERS 1` and sets
`cfg(php_max_exec_timers)`; `crates/ephpm/tests/exec_timer.rs` is `#![cfg(php_max_exec_timers)]`, so
**the entire native-timeout test suite is empty on macOS and Windows**. Its wrapper
(`ephpm_wrapper.c`) neuters `zend_set_timeout`/`zend_unset_timeout` with GNU ld `--wrap` on Linux and
notes that "macOS's ld64 and MSVC's link.exe don't support `--wrap`, so `max_execution_time` is
simply not armed there", leaving the HTTP-layer timeout as the only ceiling.

Two useful consequences for this project:

1. **This is a known limitation, not an undiscovered bug.** Anyone reporting it to php-src should
   expect "working as intended": the m4 restriction is deliberate, because
   `timer_create(CLOCK_BOOTTIME, SIGEV_THREAD_ID, SIGRTMIN)` has no portable Darwin equivalent.
2. **The monitor in this shim is exactly the thing ephpm says it does not have.** Its wrapper
   comment ends with "Future: we could add a thread-safe signal forwarding layer that delivers
   signals only to the target PHP thread." That is what `vphp_deadline_*` does, and on macOS it is
   the only path by which `Request::timeout` can be honoured at all — which is why this plugin can
   offer a per-request budget on Darwin and Windows where ephpm offers none.

## The defect the Mac found in this project, not in the port

Porting the build was the easy half. Running the suite found a real bug, and it is the kind this
repository is organised against: **it passed on Linux and would have passed a green macOS run.**

`tests/engine.rs` hung. Seventeen minutes, 99.8% CPU, one test:

```php
<?php
while (true) { }
```

under a one-second deadline. Alone, it passed in one second. In the suite, it never finished.

The 99.8% is what identified it. A deadlock burns no CPU; a spinning loop means the signal never
arrived. The mechanism is the one the reproducer above pins down: on Darwin a deadline lives in the
single process-wide `ITIMER_PROF`, so another request's re-arm or shutdown wipes it out. What made it
invisible on Linux is that Linux gets a genuinely per-thread timer, so the suite could not fail there.

An earlier draft of this section also claimed the signal could be delivered to the wrong thread and
that a neighbour could return 500 carrying another request's fatal. The minimal reproducer does not
show that, so it is retracted above; the risk is real in principle and is why ephpm neuters the timer,
but it is not something this project measured.

### The fix, and why it is not platform-specific

The shim no longer uses PHP's timer at all, on any platform — one code path is better than two, and
the Linux timer is a thing PHP may change again.

- `VPHP_INI_DEFAULTS` seeds `max_execution_time=0`, and the per-request INI write stores `0` as
  well. The write is still needed because it resets the modification stack, but writing the
  request's own value would publish it to the *shared* table — which is how the last request to run
  decided everybody's deadline.
- `vphp_disarm_php_timer()` clears anything a host's own `php.ini` armed, at request begin and again
  before the script runs.
- A monitor thread raises each deadline on the thread that armed it, by storing into **that
  thread's executor globals** — `ZEND_MODULE_GLOBALS_BULK(executor)`, then `vm_interrupt` and
  `timed_out`. This is not a trick invented here: it is what PHP's own Windows implementation does
  (`tq_timer_cb` in `Zend/zend_execute_API.c` receives a `zend_executor_globals *` and stores
  through it).
- The VM then raises `zend_timeout()` in the timed thread, between opcodes and on its own stack, so
  the fatal message, the bailout and `PG(last_error_message)` are byte-for-byte what a native
  timeout produces — which is what keeps `vphp_request_execute`'s
  `strncmp(…, "Maximum execution time of", 25)` recognising it, and what keeps the existing timeout
  test passing unchanged.

Each attached thread owns a slot in a fixed table, taken at `vphp_thread_attach()` and released in
`vphp_thread_detach()` **before** TSRM frees the globals — a stale pointer there is a write into
freed memory.

### The two regression tests, and how they were sabotaged

`crates/volucer-php-ffi/tests/engine.rs` gains two cases:

| Case | What it pins |
|---|---|
| `a_deadline_fires_while_other_requests_are_running` | the deadline fires even while requests without one are finishing, and asserts **elapsed < 30 s**, because a hang is not a test failure — it is a CI job that never ends, and the two must not be confusable |
| `a_timeout_is_delivered_only_to_the_request_that_armed_it` | the owner reports `Timeout` and four neighbours, each sleeping 2 s **inside the interpreter**, all report `Ok` |

Both were verified by restoring `zend_set_timeout()` in `vphp_request_begin` and rebuilding
(`experiments/macos/sabotage-timeout.sh`). Under that sabotage both **hang**, which is the defect's
own signature — and the script asserts that the rebuilt binary is the sabotaged one, because the
first version of it ran a stale build and reported "PASSED", which reads exactly like a test that
cannot catch the bug.

The neighbour test was rewritten once for the same reason. Its first version let the neighbours
finish quickly and it *passed under the sabotage*: the signal arrived when no neighbour happened to
be inside the interpreter. Making them sleep past the owner's deadline is what makes the delivery
deterministic.

### Results, all three platforms, real engine, `VOLUCER_REQUIRE_PHP=1` so a skip would fail

| platform | tests | `direct_load` |
| --- | --- | --- |
| macOS 12.7.6 (Intel), shared ZTS 8.5.13 | 128 passed, 0 failed | PASS |
| Linux (Ubuntu 24.04, glibc 2.39), shared ZTS 8.5.13 | 128 passed, 0 failed | PASS |
| Windows 11, `C:\php-8.5.13-zts` | 128 passed, 0 failed | PASS |

Linux was re-run because the shim is shared with it; Windows because the shim is shared with it
too — and that re-run was not a formality: the new deadline code had reached for
`clock_gettime`/`CLOCK_MONOTONIC` unconditionally, and MSVC has neither. It is `GetTickCount64`
there now. Compiling on each platform is not the same as compiling on one.

## A second Windows defect, found while re-checking an old note

The plan carried a blocked item: "why does a second per-request `execute()` crash with 0xC0000005
on Windows". It does not, any more — `direct_load` on Windows serves a GET, then a POST, then PASS,
in one process, and the engine suite is 17/17 there. But re-running it found a different failure in
the same example:

```
direct_load: FAIL: LoadLibrary(...\libvolucer_php.so): LoadLibraryExW failed
```

`module_path()` looked for all three artifact names in a fixed order and `libvolucer_php.so` came
first. Where `target/` is shared between a Linux (WSL) build and a Windows build both files exist,
so Windows tried to load an ELF file and reported a Windows loader error naming it. The fix is to
try the running platform's own artifact first and to name every path tried, so a wrong pick is
visible rather than mysterious.

## A lifetime bug the deadline table introduced, and how it surfaced

Adding a monitor that stores into other threads' executor globals introduced a hazard the first
version did not handle: **`tsrm_shutdown()` frees every thread's globals, so nothing a slot points at
survives `Engine::stop()`.** `g_engine_thread` was left set as well, so a second `start()` skipped
its own thread registration.

Two consequences, both real:

- the engine thread keeps its slot across a stop and the slot's `eg` refers to freed memory;
- `vphp_deadline_release_all()` did not exist, so a restart left the table populated.

The fix releases every slot at stop and clears `g_engine_thread`/`g_attached`, and
`vphp_thread_attach()` re-registers when the thread is marked attached but has no slot (which is how
the engine thread arrives, since `engine_start_locked()` sets `g_attached` itself).

`an_engine_can_be_started_stopped_and_started_again` was extended to arm a deadline on each round,
because without one the stale pointer is never dereferenced and the bug is invisible — which is
exactly why a two-round restart test passed before. Sabotage (`sabotage-restart.sh`, restoring the
missing release) makes it fail on round 2 and pass with the fix.

**A second, still-open observation.** With the fix in place the restart scenario still segfaults
intermittently (SIGSEGV, roughly three runs in five) after round 1 and before round 2, and it never
reproduces when the child is run by hand or under `lldb` — it is timing dependent, so the assertion
in the parent was the only thing that showed it existed. `diagnostics.rs` now reports the signal
rather than only the exit code, because "the child chose to fail" and "the child was killed by
SIGSEGV" send a reader to completely different places and previously looked identical.


**The second defect — the restart use-after-free, and the missing `tsrm_shutdown()`.**

With the restart fixes in place, the restart case still failed on macOS. It was **pre-existing**: the
shim from the previous commit reproduced it identically, and so did the *unmodified* two-round
restart test (one un-timed request per round), which means it had nothing to do with deadlines. It
was a use-after-free that a single `start/serve/stop` did not trigger and a second `start()` did:

- one round: clean;
- two rounds: **SIGSEGV**, roughly one run in three — which is why eight consecutive full-suite
  runs passed and this read as flakiness;
- two rounds with `MallocScribble=1 MallocErrorAbort=1`: deterministic, every run:
  `Possible integer overflow in memory allocation (1431655765 * 32 + 32)`. `1431655765` is
  `0x55555555`, the byte the allocator writes into freed memory, and `32` is `sizeof(Bucket)`, so
  a hash's `nTableSize` field was being read from a freed block.

Excluded by measurement, each by changing one thing and rebuilding: the deadline monitor (the
pre-change shim failed identically), `install_exit_observer()` (making it a no-op changed nothing),
`SG(server_context)`, and re-running `zend_signal_startup()` on the second start.

**The theory in this document was wrong.** It said TSRM's `is_thread_shutdown` was a one-way latch
that no second `tsrm_startup()` reset. It is not: `tsrm_startup()` sets it back to `false`
([TSRM.c:129](TSRM/TSRM.c)). The flag was a reasonable suspect and it was still false, which is
exactly why the next step was to stop theorising and get a stack.

**Two reproducers, neither containing any Volucer code, settled it:**

- [`repro-embed-restart.c`](repro-embed-restart.c) runs `php_embed_init` → execute →
  `php_embed_shutdown` twice. It completes both cycles on macOS, under `MallocScribble`. So PHP's
  own embed API *does* support a restart on this platform.
- [`repro-shutdown-steps.c`](repro-shutdown-steps.c) runs the same startup twice but tears down with
  `php_module_shutdown` + `sapi_shutdown`, which is what the shim did. Cycle 2 aborts with the same
  `1431655765 * 32 + 32`. Adding `tsrm_shutdown()` — the last line of `php_embed_shutdown()` —
  makes it pass.

The stack, from [`repro-abort-stack.c`](repro-abort-stack.c) (a `SIGABRT` handler calling
`backtrace(3)`, because lldb cannot attach on this host and `/cores` is empty):

```
php_embed_init <- php_tsrm_startup <- ts_resource_ex <- zend_new_thread_end_handler
  <- zend_copy_ini_directives <- _zend_hash_init <- zend_mm_panic <- abort
```

The chain: `php_module_shutdown()` ends with `zend_ini_global_shutdown()`, which destroys and frees
`registered_zend_ini_directives` ([zend_ini.c:30](Zend/zend_ini.c)). Only `zend_ini_startup()`
re-creates it, and that runs only from `zend_startup()`, which a second `php_module_startup()` never
reaches — both guard on `module_initialized`, which the first shutdown cleared. But TSRM's
thread-end handler is still registered, so the second `php_tsrm_startup()`'s own `ts_resource(0)`
calls it, and `zend_copy_ini_directives()` reads `registered_zend_ini_directives->nNumOfElements`
([zend_ini.c:170](Zend/zend_ini.c)) out of freed memory. `tsrm_shutdown()` is what clears the handler
(it NULLs `tsrm_new_thread_end_handler`, [TSRM.c:229](TSRM/TSRM.c)) and resets the latch.

The fix is one call at the end of `vphp_engine_stop()`. Its precondition is the one that function
already documented: every lane has detached, so the stopping thread is the last entry in TSRM's
table and the only one whose storage `ts_free_resources` walks.

The test is sabotage-verified, by [`sabotage-tsrm.sh`](sabotage-tsrm.sh). Removing the
`tsrm_shutdown()` call and rebuilding the ffi crate fails
`an_engine_can_be_started_stopped_and_started_again` every run with the message above; restoring it
passes. That step is necessary in both directions — `cc` does not track the shim's includes, so a
`.c` edit alone leaves a stale artifact and the test passes for the wrong reason, which happened once
during this investigation and was caught by checking `nm -u … | grep tsrm_shutdown`.

`restart.rs`'s child harness still sets `MallocScribble`/`MallocErrorAbort` on macOS. A defect that
shows up one run in three is the worst state for a test to be in — it reads as flakiness and a retry
"fixes" it — so the instrumentation stays as a tripwire now that the defect is fixed.


## Consequences for the workflow

The `php-engine.yml` Linux job installs Debian `-dev` packages and expects `libphp.so`. A macOS
job cannot use either the runner image or those package names, and this Mac is a developer
machine rather than a GitHub runner. The gap this item closes is therefore "the code and the
scripts are platform-correct and measured on macOS", not "CI runs it there" — a hosted macOS
runner could take the same steps, but nothing in this record has been exercised on one.
