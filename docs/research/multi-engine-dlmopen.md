# Multiple PHP engines with `dlmopen`

The experiments below test whether multiple embedded PHP engines can safely share one process.

## Why multiple embedded PHP engines are not the baseline, measured

The plan carries a table of three approaches to two PHP versions in one process, and for a long time the
`dlmopen` row was a forecast: "Linux-only, complex, and still does not make PHP extension loading or
process-global state portable". `experiments/dlmopen/` now has the measurement, and the row can be
tightened to a fact.

Two engines do load into two separate glibc link maps, with their own `libc`, their own `libssl` and their
own module registries, and **either** of them starts and serves. Only one can. The second engine segfaults
inside `php_module_startup` at its first `SG()` access, storing through `0x0c60`:

```
sapi_initialize_empty_request () at php-8.4.24/main/SAPI.c:559
559        SG(request_info).request_method = NULL;
=> movups %xmm0,(%rax)          rax = 0xc60
```

`SG()` is `*(void **)(%fs_base + sapi_globals_offset)`, and in the second namespace that read does not
return a pointer. It fails the same way for two different engines, for the same engine twice, on a separate
thread per engine, and after the first engine has shut down. A second *namespace* is harmless — with both
loaded and only the second engine started, it works — and raising `glibc.rtld.optional_static_tls` to 1 MiB
does not change it.

The reason is a glibc property rather than anything fixable here: **the static TLS surplus is per process,
not per namespace**, and it refuses on the second copy rather than giving it a block. `dlmopen` of a 1 KiB
initial-exec library succeeds once and is refused the second time with `cannot allocate memory in static TLS
block` under the default 1664-byte surplus. PHP is a heavy initial-exec user — Zend globals, SAPI globals and
the TSRM cache all resolve through it — so PHP is exactly the workload that reaches the limit.

`experiments/dlmopen/EXPERIMENT.md` records the whole narrowing: fifteen C probes and twenty shell drivers,
in the order each ruled something out, plus the two TLS results that make the failure look like a PHP bug
from the outside. Nothing
in the workspace's build graph depends on it, deliberately: an experiment that `cargo test --workspace` can
pull in is a mechanism.

**One defect came out of running it, in the repository's own build script.** `scripts/build-php-sdk.sh`
asserted its embed symbols with `nm --defined-only "$ENGINE" | grep -q " $symbol$"` under `set -o pipefail`.
`grep -q` exits at the first match, `nm` then dies of SIGPIPE, the pipeline's status is 141, and `!` turns
that into success — so the script reported a present symbol as missing. Measured 10 out of 10 times against
both a 20,801-symbol and a 15,935-symbol engine: not a race, a deterministic false negative, because either
table is far larger than one pipe buffer. The assertion failed on every real engine it was ever pointed at.
It now captures `nm`'s output once and matches against the variable, so no pipe exists to break.
