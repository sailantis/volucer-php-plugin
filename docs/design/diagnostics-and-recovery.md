# Diagnostics, testing, and recovery

This document describes the checks that exercise the real PHP engine and the failure boundaries they protect.

## Testing

Nothing requires PHP to build or test. The protocol, manifest and SDK crates are plain Rust,
`volucer-php-ffi` builds in **stub mode** with no engine, and `volucer-php-module` builds a real
shared object that reports `linked = false` — so "everything passed" cannot quietly mean "everything
skipped".

```sh
cargo test --workspace                                              # no PHP needed
PHP_SDK_PATH=~/php-sdk-static-8.5.13 cargo test -p volucer-php-ffi   # static: the FFI host
PHP_SDK_PATH=~/php-sdk-8.5.13 cargo test -p volucer-php-module       # shared: the loadable module
PHP_SDK_PATH=~/php-sdk-8.5.13 cargo run -p volucer-php-module --example direct_load
```

The `direct_load` example is the Phase 0 exit criterion: it `dlopen`s the module, checks the ABI,
starts one engine, attaches, runs a GET and a POST **and loads a real extension through `dl()`** — all
with no socket anywhere. It exits non-zero when the module has no engine, so a stub build cannot
report success.

### One bug that looked like two, and was neither

Any request carrying a content type used to abort the process on Windows, and `vm_stop` aborted at
exit. Both were the same single mistake, and both are fixed:

`zend_first_try` around `php_module_startup()` sets `EG(bailout)`, and until `zend_startup()` runs
*inside* that call, `executor_globals_offset` is still 0. `EG()` therefore resolved into whichever
globals struct owns TSRM's fast storage from address 0 — here the SAPI globals — and the assignment
landed on `SG(known_post_content_types).u.flags` and `.nTableMask`, overwriting them with a stack
pointer. Every other field of that hash stayed correct, so only the two fields that *index* it were
wrong. The mask then sent `sapi_read_post_data()` out of range on any POST, and sent
`zend_hash_destroy()` a garbage pointer at shutdown.

The startup call now runs bare, and `sapi_shutdown()` is back in `vphp_engine_stop()`. The long note in
`engine_start_locked()` records the mechanism and the measurements, because this one cost a whole
investigation: the corruption only ever reached the engine-start thread, so a test suite whose requests
ran on pooled threads passed while the identical request crashed on the thread that started the engine.

The engine-facing suite in `crates/volucer-php-ffi/tests/engine.rs` is 13 cases that only a real
engine can prove, and each one covers behaviour the shim exists for:

| Case | What would break without it |
|---|---|
| output captured, headers and status | the basic path |
| repeated `Set-Cookie` headers | collapsing them loses a cookie |
| `ob_start()` flushed before capture | `ob_start(); echo "hi";` returns an empty body |
| shutdown functions before capture | `register_shutdown_function` output is lost |
| `exit()` reported as exit, status kept | exit becomes a 500, or a truncated 200 |
| uncaught error is 500 | it comes back as `200 OK` |
| parse error is 500 | same |
| framework sets its own 5xx before a fatal | the override clobbers a legitimate status |
| request data reaches `$_SERVER`/`$_GET`/`$_POST`/`$_COOKIE`/`php://input` | the request never arrives |
| 4-thread pool isolation | a shared executor shows another thread's `$GLOBALS` |
| timeout is `Timeout`, not `Bailout` | a legitimate error page is discarded |
| a second engine is refused | two engines corrupt each other's global state |
| engine identity | version and module API are real |

`cargo run -p volucer-php-ffi --example extensions` separately proves that a statically linked host
can load a shared extension (`-rdynamic` + `dl()`/`extension=`).

`crates/volucer-php-module/tests/stop.rs` is one case, and it exists because nothing else in the tree
covered shutdown: every other engine test shares one `OnceLock` engine and never stops it, because
stopping tears down state the rest of the binary is still using. That left `vm_stop` completely
unexercised — it corrupted the heap on Windows and **no test could fail**. This one runs
start → request → detach → stop in a subprocess and asserts a normal exit, so an abort during shutdown
is observable rather than fatal to the suite.

It is also the **only** suite that runs a request on the thread that started the engine. `engine.rs`
runs on libtest's threads, and `abi.rs` and `conformance.rs` deliberately hand the engine to a parked
owner thread so libtest's per-test threads can attach to it. That is what makes `stop.rs` the suite
that can see a startup defect affecting only the starting thread — which is exactly what the
heap-corrupting bug was, and why it survived a green suite.

### The crash model is tested, not just described

The failure model above says an embedded engine is `mod_php`-like: an extension's abort or fault takes
the process down, and the engine's bailout does not contain a `longjmp` from extension code. Those are
design properties, and until `tests/extension_crash.rs` existed they were prose with no way to notice
them changing.

`tests/fixtures/volucer_probe.c` is a real PHP extension with one function per behaviour, compiled by
`volucer-php-module`'s build script against the same SDK as the module — so "built for this engine" is
true by construction rather than by a version check. Each case runs in a subprocess, because the
observation *is* the exit status:

| Case | What it proves |
|---|---|
| `volucer_probe_ok()` | control: the extension loads, is callable, and its output reaches the body |
| `abort()` | an extension abort kills the process (`SIGABRT` / `0xC0000409`), not just the request |
| null write | a fault kills the process (`SIGSEGV` / `0xC0000005`) |
| `longjmp` | a jump from extension code is **not** turned into a catchable bailout |
| undefined function | contrast: a real Zend bailout *is* contained and reported as a failure |
| `emalloc` without free | memory an extension leaks is reclaimed at request shutdown |

Verified that the suite can fail for the right reason: disabling `abort()` in the fixture fails exactly
the abort case and nothing else. The `bailout` row is what gives the fatal rows their meaning — one
contained, the others not, and the difference is the documented boundary rather than an accident.

### Diagnostics arrive without being asked for, and that took two fixes

Two defects lived in the gaps between "PHP worked" and "an operator could find out why it did not":

**The request log was empty by default.** `vphp_request_log` is documented as PHP's error-log lines for
the request, and PHP's compiled-in default is `log_errors=0` — so nothing ever reached it. Measured:
`trigger_error('…', E_USER_WARNING)` with no host ini produced `log=""` and the warning rendered into
the body. A host that had not been told to set `log_errors` had no diagnostics at all.

**A startup failure was written into a response body.** `display_startup_errors=1` means a shared
extension that fails at module startup is *displayed*, "display" for a SAPI means `ub_write`, and no
request is open at that moment. Measured with a real 8.4 extension under this 8.5 engine: PHP's
module-API mismatch appeared as HTML at the front of the *first request's body*, in a 200.

Both are fixed in the SAPI rather than in every host:

- The shim seeds `log_errors=1`, `display_startup_errors=0` and `html_errors=0` *before* the host's own
  ini lines, so a host can still override any of them — these are defaults, not policy.
  `display_errors` deliberately stays on: a fatal in the body is what a SAPI is supposed to do.
- Lines PHP produces outside a request go to a lifecycle buffer (`Engine::lifecycle_log`), which is
  where a failed extension now lands instead of in a page.
- `Engine::start` **refuses** when an extension the host declared with `extension=` did not load,
  returning `Error::ExtensionNotLoaded` with the declared names and PHP's own explanation. A start that
  "succeeded" while an extension quietly did not load is the worst shape of this failure: the engine is
  up, requests are served, and the application dies later on a missing function.
- `Engine::lifecycle_report` is the engine's own account of the boundary, and it is deliberately not
  the same thing as the log: `started php 8.5.13, module api 20250925, zts, 31 modules loaded`, one
  `declared extension did not load:` line per casualty, then `stopped php 8.5.13, 31 modules shut
  down` — or `… with a bailout during module shutdown, so later modules never ran`. It is never
  cleared, so it can be read *after* the stop, which is the only moment a supervisor can ask. This is
  the half PHP cannot answer: a clean shutdown reports nothing at all, so without it "no news" and
  "the stop never ran" look identical.

The check reads `module_registry` rather than matching PHP's message text, so it is a hash lookup and
survives PHP changing its wording. `zend_extension=` is deliberately not checked: a Zend extension
registers under its declared name (`Zend OPcache`), not its file name, so comparing the ini value would
report a false miss for a good configuration — and a false "your extension did not load" is worse than
no check.

`tests/diagnostics.rs` holds all of it down, each case in a subprocess because the engine is one per
process. `tests/fixtures/volucer_mismatch.c` is a real extension that declares an impossible
`zend_api`, so the mismatch is exercised on every platform rather than only where a second PHP tree
happens to exist. Verified both ways: removing `log_errors=1` fails the log case with `log=""` (the
original defect exactly), and skipping the registry check lets the mismatch start.

CI then caught a third defect, in the test rather than the engine: every case needs a real
interpreter, and the plain `CI` job builds the stub module, where `set_ini_entries` returns `-1`. The
panic read as "empty ini is rejected" rather than "no engine here", and it was invisible locally
because a developer's machine always has one. The child now guards on `LINKED` the way every other
engine suite does, and prints its skip on **stdout** — the parent inspects stdout, and a skip on
stderr is invisible to it.

### The recovery model is exercised, both halves

Recovery here is **process-level**: a fault in a native extension takes the process down and a
supervisor starts a new one. That is two claims, and neither was checked before `tests/restart.rs`:

- **An engine can be stopped and started again in one process.** `vm_stop` is documented as safe to
  call twice and a module as startable again; nothing ever started one twice. Covered by a child that
  runs two complete lifecycles and serves a request in each.
- **The next process is healthy after one died of a fault.** The crash suite proves the fault kills
  the process; this proves a *fresh* process starts, serves and stops cleanly afterwards — which is
  what rules out state that would outlive a process and make recovery fail for a reason unrelated to
  PHP.

The second case asserts the child died of `0xC0000005` specifically, not merely "unsuccessfully":
the child exits 3 if the fault ever returns, and a bare `!success()` would accept that and then be
proving the opposite of what it claims. Verified by sabotage — making the second start a no-op fails
the restart case, and the failure names the reason rather than reporting a bare ABI code.

### Why CI runs the engine twice, and one run is different

The suites above skip when there is no PHP engine, so that a contributor with nothing installed gets a
green run. The cost of that kindness is that a fully skipped run and a fully executed run both report
`ok`, indistinguishably.

There was a second, worse problem, and fixing the first is what exposed it. `cargo test` does **not**
build a `cdylib`, so the module that `abi.rs`, `conformance.rs`, `worker.rs` and `stop.rs` load did not
exist on a clean machine — and CI never ran `cargo build -p volucer-php-module`. `abi.rs` panicked
(`no libvolucer_php.so found beside …/target/debug`), so `CI` was **red on every push**, while the other
suites quietly skipped. Each suite also had its own private copy of the artifact search, which is how
they came to disagree about what a missing artifact means.

`volucer_php_ffi::module_artifact` is now the one search, and it builds the module when the artifact is
missing, so `cargo test --workspace` works from a fresh checkout with no preparation. `VOLUCER_NO_BUILD`
opts out for a job that builds the artifact itself.

`.github/workflows/php-engine.yml` is the other half: it links a real engine and sets
`VOLUCER_REQUIRE_PHP=1`, which turns any skip into a failure via `require_engine_or_skip` — so
`0 passed; 15 failed` replaces the misleading `15 passed` when the engine is missing.

It runs on a self-hosted Linux runner labelled `php`, **only on `push` to `main` and manual dispatch**:
this repository is public, and a self-hosted runner reachable from a fork pull request would run
untrusted code. Preparing a runner is three things — a Rust toolchain, the `-dev` packages
`scripts/build-php-sdk.sh` checks for, and a shared ZTS embed SDK at `PHP_SDK_DIR/<version>` (built
once from a source tree under `PHP_SRC_ROOT`, or passed in already built). A cached SDK is reused
only if it carries the `build-cflags` file the script writes beside the engine; one built before the
script moved to `-O3 -fno-plt -fno-semantic-interposition` is rejected and rebuilt, because PHP's
own `-g -O2` default leaves measurable per-request cost in the engine (see the comment at the
`CFLAGS` block in the script). The job exports
`LD_LIBRARY_PATH` to the SDK's `lib`: the host binary links the engine as a shared object with no
rpath for it, so without that the suites die with `error while loading shared libraries: libphp.so`
— exit 127, which reads like a missing test rather than a missing search path.

A second job covers **Windows**, on `windows-latest`. It is the platform the startup-corruption bug
came from, so leaving it out is what let that defect survive a green suite — and unlike the Linux job
it needs no machine of ours, because windows.php.net publishes a thread-safe runtime zip and a devel
pack for every release. `scripts/build-php-sdk.ps1` merges the pair into the `WindowsDevel` layout,
verifying both downloads against the publisher's `releases.json` and refusing to merge a mismatched
version or an NTS devel pack. Because the runner is GitHub-hosted, this job *does* run on
`pull_request`; the Linux job is job-level gated so it never does.
