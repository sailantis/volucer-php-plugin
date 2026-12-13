# The bounded `dlmopen` experiment

The plan asks for one thing here, and it is worth quoting precisely:

> 1. PHP 8.5 and one second version loaded into separate Linux link maps;
> 2. parallel requests on dedicated threads;
> 3. one normal extension and OPcache per engine;
> 4. `exit()`, fatal, bailout, timeout, and teardown;
> 5. repeated startup/shutdown;
> 6. symbol-resolution tracing proving extensions bind to their own engine.
>
> It passes only if extensions, signals, allocators, globals, teardown, and reinitialization remain
> isolated under repetition.

It does not pass. It fails at step 1, and the reason is not in PHP, not in the shim, and not fixable from
this repository. This file records what was measured, because a negative result that names its mechanism is
worth more than a plan item that stays open forever.

Everything below is reproducible with the scripts beside this file on Ubuntu 24.04 / glibc 2.39 / gcc 13,
against two real ZTS embed engines built by `scripts/build-php-sdk.sh`: **8.5.13** (module API `20250925`)
and **8.4.24** (module API `20240924`).

## The result, in one paragraph

Two PHP engines can be loaded into two separate glibc link maps, and **either** of them can start and serve
requests there. Only one can. The moment a second engine starts -- in a different namespace, on a different
thread, or even after the first has been shut down -- the second engine crashes inside `php_module_startup`
on its first access to its own SAPI globals, storing through an address of `0x0c60`. The fault is a
thread-local read that resolves to the wrong value, and it happens for two *different* engines and for the
*same* engine loaded twice, so it is not about the two versions disagreeing. It reproduces with the static
TLS surplus raised far beyond what two engines need, with the engine loaded as a direct dependency and
through a shim, and with each engine on a thread created for it. A second *namespace* is harmless; a second
*engine* is fatal.

## What was measured, in the order that narrows it

Each row is a separate program in this directory; the script named in the last column reproduces it. Fifteen
C programs and twenty shell drivers, of which the ones below are the ones that changed the conclusion.

| Question | Answer | Script |
|---|---|---|
| Does `dlmopen` put an engine in a real, separate link map? | Yes: link map 1, with its own copy of libc, libssl, libz, libsqlite3 and 10 objects in total. | `tsrm-cache.sh` |
| Can **one** engine start in a new namespace? | Yes, both versions, requests served: `served by 8.5.13` / `served by 8.4.24`. | `one-engine.sh` |
| Can **two** engines start in two namespaces? | No. The second segfaults inside `php_module_startup`. | `run.sh` |
| Is it about the two *versions* disagreeing? | No. The same engine twice fails identically. | `discriminate.sh` |
| Is the second **namespace** the problem? | No. With both namespaces loaded and only the second engine started, it works. | `orderings.sh`, `load-load-start-b` |
| Does it help if the first engine stops before the second starts? | No. | `orderings.sh`, `load-start-stop-load-start` |
| Does it help if each engine owns a thread created for it? | No. | `thread-probe.sh` |
| Is the TSRM cache variable shared between namespaces? | No. After A starts, `tsrm_get_ls_cache()` gives A an address and B `nil`. | `tsrm-cache.sh` |
| Is it a plain TLS-model limit? | No. A `__thread` in the named object, an `initial-exec` one, and an `initial-exec` one inside a *dependency* all work across four namespaces. | `tls-model-probe.sh`, `tls-dep-probe.sh` |
| Does starting an engine poison another namespace's TLS? | No. A fresh namespace's initial-exec block works fine after an engine started and served. | `tls-after-engine.sh` |
| Is it the static TLS surplus running out? | It is *a* TLS limit and not *this* one -- see below. Raising `glibc.rtld.optional_static_tls` to 1 MiB changes nothing. | `tls-surplus.sh` |
| Does the tunable even work on this glibc? | Yes, and it proves the surplus is **per process**, not per namespace: a 1 KiB block loads once, a second `dlmopen` of it is refused with `cannot allocate memory in static TLS block` under the default 1664-byte surplus. Raised, eight copies would fit. | `tls-budget.sh` |
| What does raising the surplus do to a block that cannot fit? | Makes the load succeed and the first access segfault -- the same signature as PHP's crash. | `big-tls.sh` |

The TLS measurements are the interesting part, because they say three separate things:

1. **The static TLS reservation is per process.** `dlmopen` does not get its own copy of the loader's
   static TLS surplus; every namespace draws from the same block. That alone rules out the naive
   "give each version its own loader namespace" story for anything with a large `initial-exec` footprint.
2. **Sizing the tunable is not a fix.** Beyond the size glibc will actually give a thread, `dlmopen`
   *succeeds* and the access faults, because the block it was handed is not inside the thread's static area.
   A refusal is the good outcome; a successful load followed by `0x0c60` is what PHP does.
3. **PHP's own TLS is not what two engines need.** One engine plus one 512-byte library is fine, so the
   budget is not a couple of hundred bytes short -- the engine that starts first is not the problem, and the
   one that dies is not out of space. It reads a value that is not a pointer.

## The fault, exactly

```
Program received signal SIGSEGV
sapi_initialize_empty_request () at php-8.4.24/main/SAPI.c:559
559        SG(request_info).request_method = NULL;
=> 0x7ffff599a6fd: movups %xmm0,(%rax)
   rax = 0xc60
   %fs_base = 0x7ffff7faa740
```

`SG()` is `ZEND_TSRMG_FAST(sapi_globals_offset, sapi_globals_struct *, v)`, which reads
`*(void **)(%fs_base + sapi_globals_offset)`. Here that read produced `0x0c60`. Before startup
`sapi_globals_offset` is `0`, and the offset that gets used is the *second* engine's own, so the address is
inside the first engine's thread block at an offset that means nothing there. The store then lands on
`0x0c60`.

The one sentence that accounts for every row in the table above: **glibc's static TLS is a bounded,
per-process resource, and a second `initial-exec` user in a second link map is served from it in a way that
does not give the caller a valid address.** PHP's engine is a heavy `initial-exec` user (Zend globals, the
SAPI globals and the TSRM cache all resolve through it), so PHP is exactly the workload where the limit is
reached.

## What this means for the product

Nothing in the plan changes, which is the point of running the experiment rather than assuming the answer.
The two primary paths are unaffected and remain the two primary paths:

- **one engine per process, many ZTS lanes** -- the direct module, `mod_php`-shaped, no hop;
- **one `volucer-php-host` process per PHP version** -- the isolated fallback, speaking the language
  protocol, which is what `side-by-side versions` was always going to require.

The three statements in the plan's own "Why multiple embedded PHP engines are not the baseline" table now
have a measurement behind each of them instead of a plausible argument. In particular the row that says
`dlmopen` is "Linux-only, complex, and still does not make PHP extension loading or process-global state
portable" can be tightened to the fact rather than the forecast: **on glibc 2.39 the second engine does not
run at all**, so the portability question never arises.

## What is deliberately not done

Steps 2 to 6 of the plan's checklist are not attempted, because they all presuppose step 1. Recording
"parallel requests on dedicated threads" as a result would be recording a test that could not run.

Two things are worth keeping from here rather than throwing away:

- **`tls-budget.sh` is the fact that would matter first to anyone who tries this again.** The per-process
  reservation, and the refusal-versus-segfault difference, are what make the failure look like a PHP bug
  from the outside.
- **The shim needed no change for any of this.** It starts in a namespace, serves a request and reports its
  lifecycle identically to the base-namespace case, which is a useful independent confirmation that the
  direct path's engine code has no assumption about where it is loaded.

## One defect this experiment found, in the build script

Not a dlmopen finding, and worth its own paragraph because it is in the repository's documented path.

`scripts/build-php-sdk.sh` asserted its symbols with `nm --defined-only "$ENGINE" | grep -q " $symbol$"`
under `set -o pipefail`. `grep -q` exits at the first match; `nm` then dies of SIGPIPE; the pipeline's
status is 141; `!` makes that a success and the script reports a symbol as missing that is present. Measured
**10 out of 10 times** against both a 20,801-symbol and a 15,935-symbol engine, because either table is far
larger than one pipe buffer. The assertion therefore failed on every real engine it was ever pointed at,
which is why the two SDKs on the development machine predate it and were built by hand.

It was found by *using* the script for the second engine here, which is the argument for the repository's
habit of measuring its own guards. The fix captures `nm`'s output once and matches against the variable, so
no pipe exists to break; `verify-guard.sh` proves it still says "missing" for a symbol that is absent, and
`sapi-struct.sh` and the rest are unchanged in behaviour.

## Reproducing

```bash
# engine B, built from a tarball if it is not already there
./build-sdk-84.sh

# the two engines, their shims, their extensions, and the main experiment
./run.sh

# the narrow probes, in the order they narrow
./one-engine.sh
./discriminate.sh
./orderings.sh
./tls-budget.sh
./tls-after-engine.sh
./thread-probe.sh
./tls-offsets.sh
./tsrm-cache.sh
./fault-detail.sh
./sapi-struct.sh

# and the two that check the build script's own guard rather than the engines
./verify-guard.sh
./guard-on-real-engines.sh
```

`sapi-struct.sh` is the one that turned "the second engine crashes" into "the second engine crashes on a
field that does not exist in both versions": 8.5 added `pre_request_init` to `sapi_module_struct`, and a
positional initializer that is one short shifts every callback after the gap. That is a real hazard for a
shim built against more than one engine, and it is *not* the cause here — this shim compiled against 8.4
initializes 8.4's fields — but it is the first thing to check before blaming the loader, which is why the
probe is kept.

`run.sh` and the probes expect `$HOME/php-sdk-8.5.13/php` and `$HOME/php-sdk-8.4.24/php`; both are
overridable through `SDK_A`/`SDK_B`. Nothing here is in the workspace's build graph, which is deliberate:
`cargo test --workspace` cannot depend on a Linux-only experiment.
