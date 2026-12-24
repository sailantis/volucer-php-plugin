# macOS notes

This record documents engine-specific behavior verified on macOS and the fixes it required.

## macOS: the timeout defect, and how it was pinned down

Found by running the suite on a real Mac with a real engine, then reduced to a standalone reproducer
so the claim does not rest on this project's shim.

**PHP's execution timer is per-thread on Linux and process-wide on macOS, which makes a per-request
deadline impossible to express with PHP's own API.** `Zend/Zend.m4` forces the feature off outside
Linux and FreeBSD (`AS_CASE([$host_alias], [*linux*|*freebsd*],, [ZEND_MAX_EXECUTION_TIMERS=no])`), so
Darwin compiles `zend_execute_API.c`'s `setitimer(ITIMER_PROF, …)` fallback — **one timer per
process**. `php_execute_script()` arms it from the shared `max_execution_time` directive and
`php_request_shutdown()` disarms it, so another request's deadline overwrites or clears this one's.

Measured with a ~200-line reproducer against the public embed API, no shim involved
([`experiments/macos/repro-zts-timeout.c`](../../experiments/macos/repro-zts-timeout.c)): thread A asks for
1 s and spins, thread B serves requests that each arm 5 s. Identical source, identical PHP 8.5.13 ZTS:

| platform | result |
| --- | --- |
| Linux | `A: timed out after 1000 ms (asked for 1 s)`, 3/3 runs |
| macOS | never fires; the outer patience alarm kills it, 3/3 runs |

The consequence here was `tests/engine.rs` spinning for seventeen minutes at 99.8% CPU. **On the
macOS/Windows ZTS build** (the `VPHP_DEADLINE_MONITOR` path) the shim therefore never arms PHP's
timer. `VPHP_INI_DEFAULTS` seeds `max_execution_time=0`, the per-request INI write uses `0` as well
(writing the request's own value would publish it to the whole shared INI table),
`vphp_disarm_php_timer()` clears whatever a host's `php.ini` armed, and one monitor thread raises
the deadline as PHP's own interrupt on the owning thread — storing into that thread's executor
globals, which is what PHP's Windows `tq_timer_cb` does. The fatal message, the bailout and
`PG(last_error_message)` are unchanged, because the interrupt still reaches `zend_timeout()` in
`Zend/zend_execute_API.c`.

**On Linux/FreeBSD ZTS there is no defect to work around**: PHP has the per-thread timer
(`ZEND_MAX_EXECUTION_TIMERS`), the shim arms it directly, and the monitor is compiled out. So the
shim's two branches are selected by `php_config.h`, not by a platform name: `VPHP_PHP_PER_THREAD_TIMER`
where PHP's timer is per-thread, `VPHP_DEADLINE_MONITOR` where it is not. That is also what closes
the ~1k-rps gap to ePHPm on `/items-fast` — ePHPm has the per-thread timer on the same Linux build,
and the monitor branch was paying a global INI lock, an INI write, a deadline slot and a condvar
broadcast on every request that carried a `Request::timeout`.

Two tests in `tests/engine.rs` pin the macOS defect, and both were sabotage-verified by restoring
`zend_set_timeout()`: `a_deadline_fires_while_other_requests_are_running` and
`a_timeout_is_delivered_only_to_the_request_that_armed_it`. Two more pin the per-thread-timer path:
`a_request_reports_the_deadline_it_is_running_under` (the budget shows in
`ini_get('max_execution_time')` and `set_time_limit()` still overrides it) and
`the_php_timer_is_disarmed_at_the_end_of_a_request` (a deadline fires, the next request does not
inherit it, and userland `set_time_limit(1)` still fires).

**The monitor thread's lifetime is the engine's, not the process's.** It is joinable and is stopped
when the last lane unregisters (or the engine stops), because a host may unload the module — the
`extension_crash` child detaches and drops `LoadedModule`, whose `dlclose` unmaps the shim's text —
and a detached thread still asleep in `pthread_cond_timedwait` inside that text segfaults on its next
wakeup. That was the Linux `extension_crash` failure: the response printed, then the process died of
SIGSEGV in the monitor. `vphp_thread_attach` is also idempotent per thread now: the engine thread
attaches twice at start (`Engine::start` and the ABI), and the second call used to take a second slot
so the table never emptied and the monitor never stopped.

This is a **known limitation of PHP's own timer on macOS and Windows**, not an undiscovered upstream
bug: `zend_set_timeout` is process-wide there, so a per-request budget cannot be built on it. Two
things follow. A host's own `max_execution_time` no longer limits anything here — `Request::timeout`
is the only budget, because a process-wide timer cannot describe concurrent requests. And this plugin
still offers a per-request budget on Darwin and Windows, where PHP's timer alone cannot express one.

**`-Wl,--export-dynamic` does not exist on Darwin**, and `ld64` rejects it outright
(`ld: unknown option`). The Darwin spelling is `-export_dynamic`; `crates/volucer-php-ffi/build.rs` now
emits the right one per platform. The same file's system-library list is also wrong for macOS: against
a *shared* engine none of `-lssl -lcrypto -lonig` is needed, because the engine's own load commands
name those libraries — measured by linking a probe with `-lphp` alone and reading `otool -L`. Adding
them failed with `ld: library not found for -lssl`, since MacPorts' copies are outside ld64's search
path.

The module's own suite in `crates/volucer-php-module/tests/abi.rs` is 14 cases that go through a real
`dlopen`, because the contract under test *is* the C ABI:

| Case | What it pins |
|---|---|
| ABI version, identity, language length | a host can refuse a module before calling it |
| NULL request / response / identity | the boundary checks rather than dereferences |
| freeing a zeroed response, twice | a host that frees on several paths is safe |
| a request with no script | refused rather than run |
| stub mode refuses every engine call | a build with no engine says so |
| a second start is refused | one engine per process |
| status, headers and body | the request path end to end |
| `exit()` is an outcome, not a failure | the error/outcome split |
| an uncaught error is a 500 with `had_fatal` | PHP reports it with `E_DONT_BAIL`, so only `PG(last_error_type)` reveals it |
| `php://input` | the body crosses without a copy |
| four concurrent lanes | ZTS really runs them in parallel, measured by wall time |

`crates/volucer-php-module/tests/conformance.rs` is the cross-repository half: it drives the real module through the **safe** views
rather than the raw structs, which is the combination a backend will actually use:

| Case | What it pins |
|---|---|
| a missing module names the path | an operator can act on the error |
| a file that is not a shared object is refused at open | a malformed image fails where it can be explained |
| a stub module is refused with a reason that says so | the build has no interpreter, not the deployment |
| identity reports language, version, module API, ZTS | the facts an extension check needs |
| a request through the builder | the safe path end to end |
| a POST body crosses | `php://input` without a second copy |
| `exit()` is an outcome | the error/outcome split survives the safe layer |
| a second start is refused | the loader does not hide the module's rule |
| four lanes run in parallel | ZTS through the loader, measured by wall time |

The engine-sharing pattern in that file is the same one the module's suite uses, and for the same
measured reason: a per-test `start` makes each test thread the engine's owner, and its exit then tears
the engine down under the others.
