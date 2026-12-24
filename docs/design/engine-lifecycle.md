# Engine lifecycle and host modes

The PHP engine is isolated behind a C SAPI shim; Rust owns the surrounding host, scheduling, and protocol work.

## `volucer-php-ffi`

One PHP engine in this process, behind the narrowest C boundary that works.

```rust
Engine::set_ini_entries("extension_dir=/opt/php/ext\n")?;   // PHP_INI_SYSTEM: before start
let engine = Engine::start()?;
let thread = engine.attach()?;
let response = thread.execute("/srv/app/index.php", &Request { /* … */ })?;
println!("{} {}", response.status, String::from_utf8_lossy(&response.body));
drop(thread);
engine.stop();
```

Two diagnostics answers are worth knowing about, because neither is obvious from the calls above:
`response.log` carries the request's PHP error-log lines (the crate seeds `log_errors=1`, so it is not
empty without being asked), and `Engine::start` **fails** with `Error::ExtensionNotLoaded` when an
extension named in the ini did not load. `Engine::lifecycle_log` is where a startup message goes —
including the ones PHP would otherwise write into a response body. See
[Diagnostics arrive without being asked for](diagnostics-and-recovery.md#diagnostics-arrive-without-being-asked-for-and-that-took-two-fixes).

The API encodes two rules rather than documenting them:

- **One engine per process.** `Engine::start` twice is an error. `Engine` is neither `Send` nor
  `Sync`, because `stop()` runs every module's MSHUTDOWN and those read the *starting* thread's PHP
  globals; other threads reach the engine through `Engine::handle()`, which is `Send + Sync` because
  attaching is per-thread state. Different PHP versions are different processes — that is the plugin
  model.
- **Every `unsafe` is in one module.** `shim` is the only place that crosses the FFI boundary, so
  "which calls can break the process" is one screen of code rather than a property to be audited at
  each call site.

Without `PHP_SDK_PATH` the crate still builds and every operation returns `Error::NoEngine`. That is
deliberate: a skipped test that reports success is worse than a failing one, so a build with no
engine *says* it has no engine instead of quietly passing.

## What a new thread must do

Not just `ts_resource(0)`. A thread that skips `php_request_startup()` **segfaults** the moment it
runs a script — that was measured, not assumed. The sequence is:

```c
ts_resource(0);                                  /* this thread's TSRM context */
php_request_startup();                           /* activate a request on it   */
zend_execute_script(...);                        /* or the engine's loop       */
php_request_shutdown(NULL);
```

Two related facts the shim is built around:

- **The engine thread must stay registered until module shutdown.** `php_module_shutdown()` runs
  every module's MSHUTDOWN, and those read thread-local globals (`ASSERTG`, for one). Freeing the
  starting thread's globals first segfaults in the first module that touches its own globals, so
  `vphp_thread_detach` deliberately leaves the engine thread's slot alone and `vphp_engine_stop`
  finishes the job.
- **An object store only exists inside a request.** `zend_create_unwind_exit()` allocates an object,
  so installing the exit observer with no request live segfaults in `zend_objects_store_put()`. That
  is the real reason the stock embed SAPI starts a request during `php_embed_init()`; rather than
  inherit the leftover-request bookkeeping that creates, the shim starts one temporary request at
  startup, uses it, and closes it.

## SAPI callbacks, and what is deliberately absent

The shim defines its own `sapi_module_struct` instead of patching `php_embed_module` afterwards.
`sapi_startup()` copies the struct and NULLs `ini_entries` on the original, and
`php_module_startup()` copies it again — so `ini_entries` set *between* those two calls is what
reaches `php_init_config()`, at the precedence PHP documents. That ordering is why INI overrides can
be honoured before startup instead of being patched in after it.

Not reused from the embed SAPI: its hardcoded `output_buffering=0` and `implicit_flush=1` (wrong for
a server that buffers whole responses), its `SG(headers_sent) = 1` (it writes to stdout), and its
initial `php_request_startup()`. Its `additional_functions` table *is* reused, because `dl()` has to
be registered there and MINIT is the only place that can happen.

## Telling exit() from a bailout

This is the subtlest thing in the crate, and the reason the script runner is a reimplementation rather
than a call to `php_execute_script()`.

A top-level `exit`/`die` reaches the engine as a pending unwind-exit pseudo-exception. Both
`zend_execute_script()` and `php_execute_script()` funnel every pending exception through
`zend_exception_error()`, and for an unwind exit that function does nothing at all — its own comment
reads *"We successfully unwound, nothing more to do"*. It releases the object, nulls `EG(exception)`
and returns `FAILURE`. So "the script called `exit()`" and "the script completed" arrive at the
caller identically.

Checking `EG(exception)` **immediately after `zend_execute()`**, before that funnel, is the only place
the distinction still exists. `run_script()` therefore inlines `zend_execute_script`'s loop, keeping
everything else from upstream verbatim — the OPcache-backed compile, the `included_files`
bookkeeping, the exception restore, the `op_array` teardown order.

The exit observer (`zend_create_unwind_exit` handlers) covers the other case, an `exit()` from a
*callback with no calling frame* such as a `set_exception_handler()` that renders an error page then
exits. There `zend_throw_exception_internal(NULL)` frees the object and bails out, and after the jump
an exit and a real bailout look identical — so the object's `free_obj` records the distinction while
it still exists.

Two status rules follow from this, and both are tested:

- A genuine bailout forces **500 unconditionally**: it is never something a script asks for, so any
  status it set describes a response it never finished producing.
- A fatal that does *not* bail (the uncaught-Throwable path uses `E_DONT_BAIL`) overrides only a
  default 200, because a framework's error handler legitimately sets its own status first.
- `exit()` is **not** an error: it keeps whatever status the script set.

## One more captured-behaviour note: Content-Type

PHP appends its default charset to an explicit `text/*` `Content-Type` itself
(`sapi_apply_default_charset`), so `header('Content-Type: text/plain')` correctly arrives as
`text/plain;charset=UTF-8`. The shim synthesizes a `Content-Type` only when the script set none, and
only appends a charset to a textual default — matching `sapi_send_headers()`, rather than inventing
`image/png;charset=UTF-8`.

## Why the engine work needs a C shim

PHP reports errors with `setjmp`/`longjmp` through `zend_try`/`zend_catch`. Those macros must not
cross an ordinary Rust frame — the unwind leaves Rust's own bookkeeping inconsistent. The split is
therefore:

- **C** owns the SAPI callbacks, the request lifecycle ordering, and the `zend_try` boundary.
- **Rust** owns thread pools, queueing, deadlines, buffers, recycling and the protocol.

That split is the whole design: the C half is the only place that touches Zend's macros and globals,
and the Rust half never sees a Zend structure.

## ZTS *or* NTS, and which artifact may have which

The thread model follows the **backend and process model**, not the module filename:

| Backend / artifact | Threading | Why |
|---|---|---|
| `embedded_language` loading `volucer_php` | **ZTS** | It serves several lanes in one process. An NTS engine has one executor and one set of SAPI globals, so concurrent lanes would share them. |
| Unix `embedded_prefork` loading `volucer_php` | **NTS** | The manager forks workers, each of which adopts the inherited engine and serves through one interpreter. |
| `volucer-php-host --listen` | **Either** | It serves one interpreter on one thread at a time. |
| Unix `volucer-php-host --serve` | **NTS** | It boots once and forks an isolated child per connection. |

`volucer-php-module/build.rs` requires a shared engine but accepts either thread model. The FFI
build accepts NTS only for single-threaded host modes; Volucer's backend loaders enforce ZTS for
`embedded_language` and NTS for `embedded_prefork`. The prefork loader also requires the module's
adopt-after-fork entry point.

Under NTS, `ZEND_TLS` becomes plain `static`, so the engine has one executor and cannot serve a
second thread. The shim refuses a second attachment; an `embedded_prefork` worker first adopts the
inherited engine on its serving thread. `tests/engine.rs` exercises the refusal for a second thread.

## Why NTS is worth having at all

**Not for speed.** Measured, and the answer is nothing: 2.41 µs per request on an NTS engine against
2.37 µs on a ZTS one built from the same tree with the same flags. A faster single thread was never
the argument, and claiming it would be the mistake this README's benchmarks section already records
once.

Two real reasons, and the second is the one that matters most:

- **Distributions ship NTS, and so do their extensions.** Ubuntu's and Debian's `php8.5-dev` gives
  headers and `phpize` for building extensions against the *NTS* module API. A ZTS engine cannot load
  any of them — the numbers differ, not just the name. An NTS engine can.
- **A real SAPI.** The worker model documented in the PHP SDK cannot implement
  `is_uploaded_file()`/`move_uploaded_file()`, because there is no SAPI and no
  `rfc1867_uploaded_files`; the FFI workaround was measured and rejected as memory-corrupting. An
  engine embedded in a process has a SAPI, so `$_FILES` behaves natively. NTS is what makes that
  available without building a ZTS engine first.

One thing an NTS build gets *simpler* rather than harder: the per-request deadline. Where PHP has no
per-thread POSIX timer (macOS/Windows ZTS) the shim needs a monitor thread and a slot per lane,
because PHP's `setitimer` is process-wide and cannot describe concurrent requests. With one
interpreter on one thread a process-wide timer is exactly right, so `vphp_arm_deadline` arms PHP's
own and the whole monitor is compiled out — as it is for a **ZTS build on Linux/FreeBSD**, where
`ZEND_MAX_EXECUTION_TIMERS` gives PHP one POSIX timer per lane thread.

## The two deadline mechanisms

Which one is compiled in follows from `php_config.h`, not from a platform name:

| Build | Mechanism | Cost per request |
|---|---|---|
| ZTS, `ZEND_MAX_EXECUTION_TIMERS` (Linux/FreeBSD) | PHP's own per-thread POSIX timer; `vphp_arm_php_timer` mirrors the budget into the per-thread `max_execution_time` entry | one `timer_settime` (+ an INI write only when the value changed) |
| ZTS, no per-thread timer (macOS/Windows) | shim monitor thread + a slot per lane | one mutex + one condvar broadcast |
| NTS | PHP's own timer; one interpreter on one thread | one `timer_settime` |

On the per-thread-timer build, `vphp_arm_deadline` arms PHP's timer directly and the whole
monitor — thread, slot table, engine lock — is compiled out (`VPHP_DEADLINE_MONITOR` is not
defined). That is ePHPm's mechanism, and it is why a ZTS build on Linux now matches ePHPm's
timeout arming cost rather than paying the monitor's. On the macOS/Windows build the monitor is
still the only way to express a per-request budget (see the macOS section below) and keeps
PHP's timer off via `vphp_disarm_php_timer()`.

## Building an NTS SDK

```sh
# Unix: fourth argument selects the thread model
scripts/build-php-sdk.sh ~/php-8.5.13 ~/php-sdk-8.5.13-nts shared nts

# Windows: assemble from windows.php.net's NTS runtime + NTS devel pack
./scripts/build-php-sdk.ps1 -Dest C:\php-sdk\8.5.13-nts -Nts
```

Both refuse a mismatched pair in either direction — NTS headers over a TS engine *and* TS headers
over an NTS engine — because the first desynchronises the TSRM cache and the second calls TSRM
functions an NTS engine does not export. Both compile, so neither is caught by the linker.

```sh
PHP_SDK_PATH=~/php-sdk-8.5.13-nts cargo build -p volucer-php-ffi --features host --bin volucer-php-host
```

## The isolated host: the other side of the crash-model trade

The direct module is a function call because PHP shares the host's address space — and that is exactly
why a fault in a native extension takes the server down. `volucer-php-host` buys the isolation back:
the same engine, the same SAPI shim, in a process of its own, reached over the language protocol.

```text
volucer-php-host --listen 127.0.0.1:9042 \
                 --ini "extension_dir=/opt/php/ext" \
                 --script /srv/app/index.php
```

It is behind `--features host` rather than in the default build, because a direct-module deployment has
no reason to compile a TCP listener. Both engine jobs build and test it, which is the only thing that
makes the feature more than a file.

What it shares with the fast path is everything that matters: `volucer-php-ffi`'s engine lifecycle, the
C SAPI shim, the request lifecycle and bailout containment. Only the transport differs, deliberately —
two implementations of "run a PHP request" would drift, and the one that drifted would be the one
nobody exercises.

What a supervisor gets:

- **`ready` on stdout**, printed after the port is bound *and* the engine started. A script waits for
  the line instead of sleeping, and the line is not printed by a worker that cannot serve.
- **A drain**: `Drain` or `Recycle` ends the connection after the request in flight, and closing the
  socket does the same.
- **Restartability**: nothing is written outside the PHP process except where the application's own ini
  says (session files), so a replacement can start immediately.

Two decisions worth stating rather than discovering:

- **One connection at a time.** The engine serves one request per thread, and this process has one
  thread, so accepting a second connection concurrently would only queue it inside PHP instead of in the
  kernel. The supervisor's answer to needing more concurrency is more processes.
- **A request that could not start is one request's failure.** `fail` reports it and the loop continues,
  because a client can legitimately ask for a script the host was not configured with, and that must not
  cost the worker.

`tests/host.rs` starts the real binary as a child and drives it through `LanguageChannel` — the client
half Volucer uses, not a hand-written one, so what is proved is that the host answers *the frames this
repository sends*. Verified by sabotage: removing `REQUEST_METHOD` from the `$_SERVER` entries fails
the round-trip case with PHP's own warning in the message.

## `--serve`: one boot, a child per connection, over the worker protocol

The isolated host above is one engine serving one connection at a time. `--serve` is the other shape,
and the one this plugin's NTS work exists for:

```text
volucer-php-host --serve --listen unix:/run/app/workers.sock --script /srv/app/index.php
```

It boots PHP **once**, binds a relay, and then `fork()`s one child per accepted connection. The child
inherits the interpreter, the loaded modules and the OPcache segment copy-on-write, so N connections
cost one boot and one code copy. It speaks the **worker protocol**, not the language protocol, and that
is the deciding design choice:

- Volucer already ships a tested client for the worker protocol, and `kind = "attach"` already spawns a
  command, gates on a `HELLO`/`HELLO_ACK`, dials `workers` connections, recycles on `max_requests` and
  rolls a successor against a predecessor. So there is **no new backend kind and no new supervisor**:

  ```toml
  [backends.app]
  kind = "attach"
  workers = 8
  command = "volucer-php-host --serve"
  ```

  `attach` exports `VOLUCER_RELAY_SOCKET` and `--serve` reads it, so the relay path appears once in the
  configuration rather than twice.

What it is worth, and what it is not:

- **Worth: memory and boot cost.** Volucer's own `attach` figures report **89% less resident memory for
  the same 16 workers** than an executed pool, because fork shares the interpreter and preloaded code.
  A child that recycled is replaced from the same warm master, so `max_requests` is cheap rather than a
  re-boot.
- **Worth: a real SAPI.** The engine keeps one, so `is_uploaded_file()`, `$_FILES` and `Content-Type`
  charset handling are native. This is the one capability worker mode cannot offer, and it is the
  strongest reason to choose this mode.
- **Not worth: throughput.** NTS against ZTS measured 2.41 µs against 2.37 µs per request — no
  difference, and ZTS nominally ahead. Do not claim speed.

Five things a reader would otherwise have to rediscover, each of which is a failure that looks like
something else:

- **`opcache.enable_cli=1` is not optional here.** PHP ships it `0`, and an embed SAPI with a CLI-family
  name counts as `cli` for that purpose. Without it the engine serves requests with OPcache enabled and
  *nothing cached*, so every forked child compiles every script — the mode's whole benefit gone, with no
  error to notice. The shim seeds it, and `the_engine_serves_with_opcache_enabled_and_caches_the_script_it_ran`
  pins it. (The SAPI is named `fastcgi`, which OPcache's allowlist accepts directly on 8.3/8.4; the seed
  is what a `cli` or `phpdbg` name would need, and it is harmless under any other name.)
- **`opcache.file_update_protection` makes a freshly written file uncacheable** for two seconds. A test
  that writes a `.php` file and immediately runs it therefore observes an enabled OPcache that caches
  nothing, which is a measurement artefact rather than a bug. The suite backdates its fixtures.
- **The child must close the listening socket** and the master must close the accepted one. An inherited
  listener keeps the relay reachable after the master exits, and a master-held copy keeps the connection
  alive after the child does.
- **A worker must answer `PING` if it advertises `answers_ping`.** A supervisor's keepalive cannot tell
  silence from a dead peer, so a silent worker is retired at the first idle read — measured elsewhere as
  96 children retired and 96 replacements in one idle minute.
- **A response is one write, not four.** `write_frame` flushes per frame, which is right for a request
  (the writer then waits for the answer) and wrong for an answer, where head, body, end and logs are all
  known at once. Composing them into one buffer took the hop from 111 µs to 96 µs and throughput from
  **8,331 to 9,710 rps** on `examples/hop_cost.rs`.

`tests/serve.rs` runs the real binary and asserts the four facts that are easy to get wrong: a child
really is a `fork()` of the master, it inherits an **enabled** OPcache, `PING` is answered and the
connection survives it, and every connection reaches its own child. Verified by sabotage: disabling the
adoption guard and the parent-pid check together changes nothing, which is the honest answer — `--serve`
forks on the thread that booted the engine, so the child's inherited owner identity already matches.
`adopt_after_fork` is what makes the mode work when a master forks on a *different* thread, and
`adoption_is_refused_in_the_process_that_started_the_engine` covers the half a single process can reach.

**Unix only.** Windows has no `fork()`, so it gets the honest alternative rather than a pretence: N
`volucer-php-host --listen` processes, each dialling one slot. Same protocol, same supervisor, no shared
boot — that is `worker`'s memory profile with a real SAPI, and it is a legitimate reason to choose it
(uploads), not a reason to expect `attach`'s numbers.

### What the relay hop costs, and why Volucer does not fork itself

The obvious alternative is for **Volucer to `fork()` itself** after accepting: the child inherits the
client's socket, so there is no relay, no supervisor and no second process at all. That is strictly
better on latency, and it is not what was built. The reason is measured rather than argued.

`examples/hop_cost.rs` runs one engine in one process and executes the same request two ways —
`Thread::execute` in-process, and through a forked child over a `socketpair` speaking the worker
protocol — then prints a **socket floor**: a bare ping-pong on a `socketpair` with no PHP and no frames.
On a WSL2 VM (which is the pessimistic case: this hypervisor's syscall cost is high):

| | µs per request |
|---|---:|
| in-process (`Thread::execute`) | 7.3 |
| over the relay | 103.0 |
| **hop** | **95.7** |
| socket floor (no PHP, no frames) | 32.9 |
| …of which framing and the extra process hops | 62.8 |

So the hop is **real but mostly not Volucer's**: a third of it is this VM's cost for one unix-socket
round trip, which no design removes, and 63 µs was above that floor. Batching the response's four frames
into one `write` (see `write_response`) took the hop from 111 µs to 96 µs — **+17% throughput for one
`Vec` per response** — which is exactly the kind of win the `--serve` design can make *because* the
framing is its own code.

Why that still does not justify forking Volucer:

- **Volucer cannot reach a safe fork point.** This master is verified single-threaded in its fork window
  (`/proc/<pid>/task` → 1); Volucer at `accept` time is not. It holds a runtime with blocking-pool
  threads, a thread per attached worker (each blocked on a read for the worker's whole life), observer
  and watcher threads, and it may hold a `pool::LOCK` or an `lifecycle` spawner mutex. `fork()` from a
  multithreaded process copies locks held by threads that do not exist in the child, and there is no
  `pthread_atfork` discipline anywhere in the tree to make that safe. That is a class of bug that does
  not fail a test suite.
- **The child would inherit more than an engine.** Volucer's `Dispatcher`, its `Arc`'d `Backend`s —
  including a live attach pool with connected sockets — and an inherited `Mutex`/`OnceLock` graph. The
  child needs one engine and one socket and must own nothing else, which means the fork has to happen
  in a process whose only job is to serve a connection. That process is `volucer-php-host`.
- **The hop is a fixed cost per request, not a per-core cap, and Volucer's own saturation numbers say it
  barely matters.** Measured on the 12-core rig: ePHPm `worker` (the hop, over a pipe) **151,735 rps**
  against `embedded_language` (no hop at all) **155,468 rps** — **2.4%**. Latency and throughput are
  different questions, and the one an operator buys hardware for is the second.
- **The alternative Volucer already has is the module.** If the hop must go, `embedded_language` removes
  it by loading the interpreter into Volucer's address space — the same trade `mod_php` makes, without
  the fork.

`--serve` is therefore the right answer for *process isolation with a real SAPI*, and `embedded_language`
is the right answer for *no hop*. Forking Volucer would be the right answer for neither: it would take
the module's unsafety (the interpreter and the server in one address space), add fork's unsafety (a
multithreaded fork point), and keep the hop's cost in memory rather than in latency.

**One honest caveat about that last table.** A `socketpair`-based measurement is deliberately the
cheapest relay (no path, no bind, no `accept`) but it also has a *sleeping* client: one request in flight,
so each round trip pays a full context switch. A pool with N connections in flight overlaps those waits,
which is why the end-to-end number (2.4%) is far smaller than the per-request latency. Both are true, and
the 2.4% is the one to size a deployment on.

The hash is hand-written, in [`volucer-module`'s `install.rs`](https://github.com/sailantis/volucer/blob/main/crates/volucer-module/src/install.rs), rather than using a `sha2`
dependency, which is a deliberate trade: the crate has no hashing dependency and this is its only use.
A hand-written SHA-256 is worth nothing without published vectors, so the FIPS 180-4 ones are in the
unit tests — including the one-million-`a` case, which is what exercises padding and the length field
— and a real 14 MB engine DLL was cross-checked against Windows' own `certutil`.

Windows needed a second fix for the same reason. `LoadLibraryExW(path, NULL, 0)` resolves a DLL's
dependencies against the **process** search order and *not* against the DLL's own directory, so the
same "works on the build machine" failure applied even with the engine in the right place. Measured:
`php8ts.dll` beside the module in a directory off `PATH` failed with `ERROR_MOD_NOT_FOUND`, and
`LOAD_WITH_ALTERED_SEARCH_PATH` fixes it. `volucer-module`'s loader now passes that flag, and the
suite passes with **no PHP directory on `PATH` at all**.
