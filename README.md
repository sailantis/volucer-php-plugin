# volucer-php-plugin

The PHP runtime plugin for [Volucer](https://github.com/sailantis/volucer).

Volucer's core is language-agnostic: it owns the HTTP listener, routing, TLS, static files and
process supervision, and speaks a versioned binary protocol to whatever serves a request. This
repository is the PHP side of that protocol — a small executable that embeds one PHP engine and
answers Volucer over a socket.

**One PHP version per runtime process.** PHP 8.5 and 8.3 run as two installable plugins, so a single
Volucer instance can route one site to 8.5 and another to 8.3 without either engine seeing the
other. Loading several Zend engines into one address space is what this design exists to avoid: they
share process-global allocator, SAPI, signal and extension state, and an extension compiled for one
module API cannot be loaded by the other.

**Two threading models, one per artifact.** The loadable module is built for a thread-safe (ZTS)
engine because it serves several lanes at once; the isolated host process accepts either and is the
only artifact a non-thread-safe (NTS) engine may back, which is what lets it load a distribution's
extensions and use a real SAPI for uploads. The rule is enforced at build, manifest and load time
rather than documented — see [ZTS *or* NTS](#zts-or-nts-and-which-artifact-may-have-which).

## Status

The engine-embedding layer works end to end against a real PHP 8.5 engine, in both threading models, and
both network shapes of the host work: one engine per process, and one boot with a `fork()`ed child per
connection.

| Part | State |
|---|---|
| `volucer-language-protocol` | Implemented: framing, checksum negotiation, both channel halves, streaming, telemetry, round-trip tests |
| `volucer-plugin` | Implemented: manifest, ABI negotiation, path validation, plugin discovery |
| `volucer-php-sdk` | Implemented: locates and validates a PHP embed SDK, refusing a version mismatch and either thread-model mismatch (NTS-over-TS and TS-over-NTS) |
| `volucer-php-ffi` — C SAPI shim | Implemented: engine lifecycle, SAPI callbacks, request lifecycle, bailout containment, response capture; compiles for a **ZTS or an NTS** engine, with the thread model selecting the deadline mechanism |
| `volucer-php-ffi` — Rust wrapper | Implemented: `Engine`/`Handle`/`Thread`/`Request`/`Response`, stub mode without an SDK, and `Error::ThreadTaken` for the second attach an NTS engine must refuse |
| `volucer-php-module` | Implemented: `volucer_php.so`/`.dll`, a nine-function C ABI over one engine, direct in-process requests, and the optional worker entry points |
| `volucer-module` (loader) | Implemented in the Volucer repository, not here — see [Where the loader lives](#where-the-loader-lives) |
| `volucer-module` (manifest, discovery, package verification) | Implemented in the Volucer repository: a package's self-description, and the check that what it describes is what it contains |
| `volucer-plugin` | A re-export of those types, so this repository has one dependency to name rather than a second definition |
| `embedded_language` backend | Implemented in the Volucer repository against this module, in both `per_request` and `worker` modes |
| Package assembly (`--example package`) | Implemented: writes the manifest from the SDK and verifies the result |
| `volucer-php-host` executable | Implemented: two modes. `--listen` serves PHP over the language protocol, one process per worker. `--serve` (Unix, NTS) boots once, `fork()`s a child per connection and speaks the worker protocol, so Volucer's existing `attach` backend supervises it. Both take `--features host`; `--serve` adds `serve` |
| `--serve` fork-per-connection | **Implemented and measured**: one boot shared by every child, an inherited *enabled* OPcache, `PING` answered, one child per connection, and a real SAPI (so uploads work). 89% less resident memory for the same worker count is Volucer's own `attach` figure; throughput is unchanged and must not be claimed |
| `dlmopen` multi-engine | **Measured and refused**: one engine per link map works, a second crashes in `php_module_startup` — see [the record](#why-multiple-embedded-php-engines-are-not-the-baseline-measured) |

## Crates

### `volucer-language-protocol`

The wire format, and **both** ends of it. The client half (`LanguageChannel`) is what Volucer's
backend will use; the runtime half (`RuntimeChannel`) is what the host executable uses. They share
one header, one flag set and one message set, so a field added on one side and not the other fails to
build rather than desynchronising a connection.

- 16-byte little-endian frame header, `crc32c` payload checksum, negotiated per connection.
- A JSON head and raw-byte body: the head is read once per request and can gain an optional field
  without a protocol bump; the body never crosses a JSON encoder.
- `body_len` is authoritative *and* the last body frame carries `LAST`. `None` means streamed, which
  is a distinct claim from `Some(0)` — a zero-length body is a real answer.
- Telemetry (`Log`, `Metric`) is legal between any two frames and is skipped or collected rather
  than failing the request.

### `volucer-plugin`

A thin re-export of the manifest and discovery types, which now live in `volucer-module` in the
Volucer repository. It exists so this repository names one dependency rather than duplicating a type
the host already enforces; see [Repository boundary](#repository-boundary) for why that moved.

`plugin.toml` still describes: ABI, language, exact runtime version, PHP/Zend module APIs, target
triple, artifacts (`module` and/or `host`), extension directory, and capabilities.

- A **major** ABI mismatch is refused; a newer minor is accepted, because additions are additive.
- A PHP package must declare `php_api` and `zend_module_api`. A version string alone is not enough:
  two 8.5 builds with different module APIs cannot share extensions.
- **An artifact follows from a capability, in both directions.** A package that claims `embedded` must
  name a `module`; one that claims `isolated_host` must name a `host`; and a declared artifact with no
  capability that would select it is refused, because it is always a mistake.
- Manifest paths must stay inside the package — a package cannot name `../host` as its executable.
- Discovery is explicit: `VOLUCER_PLUGIN_PATH` or a configured directory. There is no implicit search
  of the executable's own directory, so `plugin` versus `attach` is a configuration decision rather
  than a property of the filesystem.
- A directory that exists but has an invalid manifest is an error, not a silent skip: a plugin the
  operator believes is installed must not disappear.

### `volucer-php-ffi`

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
[Diagnostics arrive without being asked for](#diagnostics-arrive-without-being-asked-for-and-that-took-two-fixes).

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

### `volucer-php-module`

Loadable PHP: one engine per host process, behind a nine-function C ABI. This is the `mod_php` shape —
a request costs a function call, not a socket round trip.

```c
int abi = vm_abi_version();              /* refuse anything but VM_ABI_VERSION */
vm_identity id;  vm_identity(&id);       /* language, version, linked, zts, module_api */
vm_start(NULL);                           /* once, from one thread */
vm_thread_attach();                       /* per lane, before its first request */
vm_request req = { /* borrowed buffers */ };
vm_response out = {0};
if (vm_execute(&req, &out) == VM_OK) { /* out.outcome, out.status, out.body, out.headers */ }
vm_response_free(&out);
vm_thread_detach();
vm_stop();                                /* on the thread that called vm_start */
```

Four rules the ABI encodes rather than documents:

- **Error and outcome are separate.** `vm_execute` returns `VM_OK` whenever a response exists,
  including one from `exit()` or a bailout; `out.outcome` says how the script ended. Folding the two
  together reports a fatal `exit()` as a transport failure and loses PHP's error page.
- **No Rust type crosses the boundary.** Pointers, lengths, integers and module-owned buffers only. A
  `String`, `Vec`, `Result` or `&str` would make the contract depend on Rust's layout and version.
- **No panic reaches the host.** A panic across `extern "C"` is undefined behaviour, so every entry
  point that can run plugin code catches it and returns `VM_ERR_PANIC`.
- **One engine per process, and its life is the process's.** `vm_start` twice is `VM_ERR_ALREADY_STARTED`.
  The engine is held in a `ManuallyDrop` on the starting thread deliberately: a thread-local `Engine`
  would run `engine_stop()` when that thread exited and tear the engine down under every other lane.
  Measured as a batch of `SIGSEGV`s and `no PHP engine` errors before the fix.

Without `PHP_SDK_PATH` the crate still builds — into a real shared object that reports
`linked = false`, returns `VM_ERR_NO_ENGINE` from every engine call, and makes `direct_load` exit
non-zero. A stub says it is a stub.

#### A loadable module cannot embed a static engine

Three probe results decided the build shape, and two of them contradict the intuition:

| Probe | Result |
|---|---|
| Rust `cdylib` + statically linked C engine | **1** exported symbol (`module_entry`); the engine's stayed hidden, on Linux and Windows |
| Add `-Wl,--export-dynamic` | No change — rustc also passes a `local: *` version script for `cdylib`, which wins |
| Second version script re-exporting `*` | Works with rust-lld, **rejected by GNU ld** (`anonymous version tag cannot be combined with other version tags`) |
| `cdylib` + **shared** engine | Exports only its own ABI; engine appears as `NEEDED` |

So `build.rs` refuses a static SDK with that explanation. This is the opposite of `volucer-php-ffi`'s
choice, and deliberately so: an *executable* exports symbols when told to, a *shared object*'s export
table is already fixed. Same engine, different container.

#### What `RTLD_GLOBAL` actually buys

The header says "load with global visibility or extensions fail". True of the loader path, and
narrower than the summary:

- An extension loaded **through PHP** (`extension=`, `dl()`) resolves against the engine, because the
  engine is a `NEEDED` dependency and PHP's own `dlopen` runs inside the engine's scope. Measured
  working even under `RTLD_LOCAL`.
- An extension loaded **by the host from the main program's scope** does not. Measured with a C
  loader: `RTLD_LOCAL` → `undefined symbol: zend_wrong_parameters_count_error`; `RTLD_GLOBAL` → loads.

`RTLD_GLOBAL` is therefore the default, for the case a host can actually hit. `VOLUCER_PHP_RTLD=local`
exists so the difference can be reproduced rather than believed.

#### The test harness models the host, not libtest

The ABI requires `vm_start` and `vm_stop` on the same thread, and every other thread to detach before
it exits. libtest runs each test on a fresh thread, so the suite starts the engine on a dedicated
owner thread that parks for the process's life, and attaches through a guard that detaches on drop.
Without that, the first engine test passed and every later one saw a TSRM failure — which is the same
constraint a real host has, for the same reason.

### Where the loader lives

The host side of the ABI ? `dlopen` with global visibility, the ABI check, complete symbol resolution and
the safe `RequestView`/`ResponseView` types ? is **`crates/volucer-module` in the Volucer repository**, not
here.

**The ABI version is a promise the host makes**, not an agreement between two peers: a module may only use
entry points that some Volucer release implements, so the loader's version has to be Volucer's version. A
module that pinned `volucer-module` from this repository would be pinning a number that could drift from
the server it has to run under.

This workspace consumes it by git tag, in `crates/volucer-php-module/tests/conformance.rs`, which is what
makes the conformance test a statement about one release:

```toml
[dev-dependencies]
volucer-module = { git = "https://github.com/sailantis/volucer", tag = "v0.10.0-rc.4" }
```

The split is deliberate and it is what keeps each CI self-contained: Volucer tests the loader against a
fixture module it builds itself (no PHP SDK needed on any platform), and this repository tests the real
`volucer_php` through that loader. Neither job can pass by accident on a machine that lacks the other half.

## Building PHP

The PHP engine is **not** vendored here. A plugin build needs a PHP *SDK* — headers plus an embed
library — which is a different artifact from a PHP runtime.

### What the SDK must contain

The `volucer-php-sdk` crate knows three layouts and validates whichever it finds:

**`nested-include`** — headers under `include/php/`, the shape a static-php-cli `--build-embed` tarball has:

```
include/php/{main,Zend,TSRM,sapi}/…    headers
lib/libphp.a                           Linux, macOS (ZTS)
lib/php8embed.lib                      Windows (static ZTS embed)
```

**`windows-devel`** — windows.php.net's release zip merged with its devel pack:

```
include/{main,Zend,TSRM,sapi}/…        headers (note: no `php/` level)
php8embed.lib                          at the release root
dev/php8ts.lib  lib/php8ts.lib         import library for php8ts.dll
php8ts.dll                             the shared ZTS engine
```

**`windows-devel-only`** — a devel pack alone. It has headers and `lib/php8ts.lib` but no
`php8embed.lib` and no engine, so it **cannot link**. Merging the devel pack into the release zip of
the *same version* is what turns it into an SDK.

A **shared** Unix build produced by `scripts/build-php-sdk.sh` is the same `UnixDevel` shape, and
the engine's name differs by platform: `lib/libphp.so` on Linux, `lib/libphp.dylib` on macOS. Darwin
actually writes both, with identical content; the inspector accepts either. On macOS the dylib's
`install_name` is `@rpath/libphp.dylib`, which is what makes the module's `@loader_path` rpath
resolve it from a plugin package — see [experiments/macos/MACOS.md](experiments/macos/MACOS.md).

Check any directory before building:

```sh
cargo run -p volucer-php-sdk --example inspect -- C:\php-8.5.13-zts
```

### Validated against a real Windows tree

```
layout          WindowsDevel
embed library   C:\php-8.5.13-zts\php8embed.lib
engine import   C:\php-8.5.13-zts\lib\php8ts.lib
engine dll      C:\php-8.5.13-zts\php8ts.dll
header version  8.5.13
engine version  8.5.13
thread safety   Zts
shared engine   true
defines         ZTS=1 ZEND_WIN32 PHP_WIN32 ZEND_DEBUG=0
```

Three facts about that tree are worth recording, because each was checked rather than assumed:

- `php8embed.lib` contains `obj\Release_TS\sapi\embed\php_embed.obj` — five `Release_TS` paths and
  zero non-`TS` ones. It is a genuine ZTS embed archive.
- The engine reports `ZEND_THREAD_SAFE`, `Thread Safety => enabled` and
  `PHP Extension Build => API20250925,TS,VS17`.
- `config.w32.h` carries **no** `#define ZTS 1` and no `--enable-zts` in `CONFIGURE_COMMAND`. The
  win32 configure defaults to thread safe and passes no flag, so the headers still need `-DZTS=1`
  forced by the build script — which is exactly what `Sdk::defines()` returns.

### Why the SDK checks exist

Each one catches a mistake that compiles:

| Check | The mistake it catches |
|---|---|
| headers vs engine version | a devel pack from one release merged into another release's folder |
| `--disable-zts` over `php8ts.dll` | a NTS devel pack over a TS engine: TSRM symbols mismatch, or a crash on the second thread |
| an embed library must exist | a devel pack alone, which would otherwise fail as a missing archive rather than as a layout mistake |
| header version parsed, never assumed | a tree whose `include/` was not replaced when the binary was |

### Build prerequisites beyond Rust

| Need | Why |
|---|---|
| C/C++ toolchain | the SAPI wrapper, and PHP's C++ dependencies (ICU) at link time |
| MSVC 14.44 on Windows | the toolset PHP 8.5.13 itself was built with (`PHP_LINKER_MAJOR 14`, `MINOR 44`) |
| NASM, on x86-64 Linux | `aws-lc-sys` assembles its crypto |
| The SDK's static dependency archives | `libssl`, `libcrypto`, `libxml2`, ICU, zlib, in dependency order |

**`libclang` is not on the critical path.** Volucer's Rust side calls 28 small `vphp_*` C functions
and no PHP function directly; every Zend struct access lives in the C wrapper. Those signatures are
written by hand, so `bindgen` — and its `libclang` requirement — can be avoided entirely for the
functions the plugin needs.

### Where the SDK comes from

On Unix, build one from a php.net release tarball with `scripts/build-php-sdk.sh` (see
[Building one from source](#building-one-from-source)):

```sh
scripts/build-php-sdk.sh ~/php-8.5.13 ~/php-sdk-8.5.13 shared zts
export PHP_SDK_PATH="$HOME/php-sdk-8.5.13"
```

A prebuilt tarball in the `nested-include` layout works the same way — unpack it and point
`PHP_SDK_PATH` at the directory.

On Windows, the two upstream zips are a runtime and a devel pack, and neither is an SDK on its own —
one has the engine without headers, the other headers without an engine. Merge them with the script,
which verifies both against the publisher's `releases.json` and refuses a mismatched version or an
NTS pack:

```powershell
./scripts/build-php-sdk.ps1 -Dest C:\php-sdk\8.5.13
```

Doing that merge by hand is where the expensive mistake lives: a devel pack from one release dropped
into another release's folder compiles, links, and behaves incorrectly. Check
`include/main/php_version.h` against the manifest's `runtime` before building.

### Distributions ship NTS, and no embed library

Ubuntu's and Debian's `php8.5` and `php8.5-dev` packages are **always NTS** — `main/php_config.h`
carries `/* #undef ZTS */` — and `php8.5-dev` provides headers and `phpize` for building extension
`.so` files, not `libphp.a`. Debian does not ship a ZTS build at all, so a Linux plugin needs an SDK
tarball or a source build. `php -i | grep "PHP Extension Build"` showing `NTS` is the quickest way to
identify one.

This used to read as a dead end, and for the *module* it still is. For `volucer-php-host` it is the
opposite: the distro's NTS headers are exactly what its extensions were compiled against, and a host
process is single-threaded anyway. What is missing is only the embed library, which
`--enable-embed=shared --disable-zts` supplies.

### Building one from source

`scripts/build-php-sdk.sh ~/php-8.5.13 ~/php-sdk-8.5.13 [static|shared] [zts|nts]` produces the
`UnixDevel` layout and refuses to finish unless the engine exports the embed entry points and the
thread model matches what was asked for — ZTS by default, and (for a static build) `_tsrm_ls_cache`
defined. On a 12-core WSL2 host the static build takes about 3½ minutes.

A **release tarball** needs no `bison` or `re2c` — it ships pre-generated `zend_language_parser.c`,
`zend_language_scanner.c` and the ini parsers. Only a git checkout regenerates them. The distro
packages needed are `libxml2-dev libsqlite3-dev libonig-dev libzip-dev libpng-dev libssl-dev
libcurl4-openssl-dev pkg-config` plus `gcc g++ make`.

Three flags decide whether the result is usable:

| Flag | Why |
|---|---|
| `--enable-zts` | without it the engine is NTS and every request serialises on one interpreter |
| `--enable-embed=static` | the default here: one self-contained host binary, no `LD_LIBRARY_PATH`, no rpath, no engine object to ship beside it |
| `--enable-embed=shared` | the alternative, and what a distribution-hosted build produces; useful when the engine must be swappable without relinking |

`--disable-all` with an explicit enable list keeps the build small; `--enable-pdo` is required
alongside `--with-pdo-sqlite`, or configure refuses the pair.

**`ext/` headers must be copied in.** `make install` does not install them, and the shim includes
`ext/standard/dl.h` to expose `dl()` — the only hook that can register a global function during
MINIT. The build script does this and fails loudly if the header is missing, because the alternative
is a compile error three layers away from its cause.

### Static is the right default for the FFI crate, and it was measured

A static engine is linked into the host binary. That has one consequence worth stating plainly,
because it is the opposite of what a shared-engine intuition suggests: a statically linked executable
exports **no** dynamic symbols, so a shared extension loaded at run time cannot resolve `_emalloc_80`
or anything else from the engine, and the process aborts immediately:

```
undefined symbol: _emalloc_80
```

Exporting the symbols fixes it. `build.rs` emits `-Wl,--export-dynamic` on Unix, and with that
present both loading paths work — `extension=` in php.ini at module startup, and `dl()` at run time:

```
loaded=1
hello from a dynamically loaded extension
```

**This is an executable's answer, and it does not carry over to a shared object.** For
`volucer-php-module` the reverse is true and the same flag is useless; see
[§ A loadable module cannot embed a static engine](#a-loadable-module-cannot-embed-a-static-engine).
Two crates, one engine, opposite linkages — the container decides which.

Verified against a from-scratch static SDK on Linux, including an extension that itself links
`libz`, and verified **not** to work without the flag. `-rdynamic` alone was measured as sufficient;
`-pie` and `-no-pie` both link cleanly, so no PIE-specific link flag is needed (the `-prefer-non-pic`
in PHP's own `CFLAGS` is a no-op hint on x86-64, and every object was checked for non-PIC `.text`
relocations: zero).

Two more static-link facts:

- **An unreferenced archive member is not linked, so its symbols are not exported.** The archive is
  not the whole engine: `ld` pulls a member only to satisfy a reference, so `Zend/zend_gdb.o` — which
  nothing in the host or in PHP's own objects reaches — was dropped from the binary and its symbols
  were absent from the dynamic symbol table. It stayed hidden because `opcache.so` used to reach it
  through a lazy PLT slot; once the engine was compiled with `-fno-plt` (see
  `scripts/build-php-sdk.sh`), the same calls became `R_X86_64_GLOB_DAT` entries that `dlopen`
  resolves **eagerly**, and loading OPcache failed outright:

  ```
  Failed loading .../lib/opcache.so: undefined symbol: zend_gdb_unregister_all
  ```

  which then reads as `Call to undefined function opcache_is_script_cached()` — a fork-per-connection
  job whose OPcache assertions all fail at 500 with no hint of the cause. `build.rs` names
  `zend_gdb_unregister_all` with `-Wl,-u`, which makes the linker treat it as referenced, pull the
  member in, and (with `--export-dynamic`) publish it. `-u` is deliberately one symbol rather than
  `--whole-archive`: whole-archiving `libphp.a` adds every unreferenced optional-extension object
  (the pcre2 and lexbor members alone are ~7000 symbols) to every static host. Repro'd and fixed
  against a from-scratch static NTS 8.3.38 SDK: the `serve` suite fails 5 tests without the flag and
  passes all 11 with it, and the host then exports every non-libc symbol `opcache.so` needs.
- **`libonig` is a runtime dependency.** Debian's `libonig-dev` ships only `libonig.so`, so
  `ext/mbstring/php_mbregex.o` leaves ~56 `onig_*` symbols unresolved statically. `build.rs` links
  `-lonig`, and the host needs `libonig.so.5` at run time. Everything else in this `--disable-all`
  configuration resolves from the system.
- **The static archive defines `_tsrm_ls_cache`.** `nm` reports it as `B` with no address because it
  is thread-local, which is exactly what makes `ZEND_ENABLE_STATIC_TSRMLS_CACHE` correct for a static
  engine — and wrong for a shared one, which exports `tsrm_get_ls_cache` instead. `Linkage` drives
  the define from the artifact, not from the platform.

### Verified: the engine embeds and threads truly run in parallel

Built from `~/php-8.5.13` on WSL2 (PHP 8.5.13, 53 MiB SDK, 289 headers, 47 MiB `libphp.so`):

```
sapi=embed zts=1 version=8.5.13
embedded:8.5.13:1
```

The `ZTS_V`/`ZEND_THREAD_SAFE` values are 1, as a ZTS build should report. A CPU-bound scaling run
(each thread executing 2,000,000 PHP loop iterations) is the test that distinguishes real ZTS from a
build that merely reports it — an NTS engine serialises and the total grows linearly with thread
count:

| threads | total | per thread |
|---:|---:|---:|
| 1 | 0.013 s | 0.013 s |
| 2 | 0.012 s | 0.006 s |
| 4 | 0.018 s | 0.005 s |
| 8 | 0.023 s | 0.003 s |

Per-thread cost falls roughly in proportion to the thread count, which is parallelism rather than a
queue. A separate isolation check had each thread set `$GLOBALS['who']` and read it back after a
30 ms sleep: every thread saw its own value and no other, so TSRM is providing real per-thread state.

### What a new thread must do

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

### SAPI callbacks, and what is deliberately absent

The shim defines its own `sapi_module_struct` instead of patching `php_embed_module` afterwards.
`sapi_startup()` copies the struct and NULLs `ini_entries` on the original, and
`php_module_startup()` copies it again — so `ini_entries` set *between* those two calls is what
reaches `php_init_config()`, at the precedence PHP documents. That ordering is why INI overrides can
be honoured before startup instead of being patched in after it.

Not reused from the embed SAPI: its hardcoded `output_buffering=0` and `implicit_flush=1` (wrong for
a server that buffers whole responses), its `SG(headers_sent) = 1` (it writes to stdout), and its
initial `php_request_startup()`. Its `additional_functions` table *is* reused, because `dl()` has to
be registered there and MINIT is the only place that can happen.

### Telling exit() from a bailout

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

### One more captured-behaviour note: Content-Type

PHP appends its default charset to an explicit `text/*` `Content-Type` itself
(`sapi_apply_default_charset`), so `header('Content-Type: text/plain')` correctly arrives as
`text/plain;charset=UTF-8`. The shim synthesizes a `Content-Type` only when the script set none, and
only appends a charset to a textual default — matching `sapi_send_headers()`, rather than inventing
`image/png;charset=UTF-8`.

### Which linkage decides `ZEND_ENABLE_STATIC_TSRMLS_CACHE`

The TSRM cache is a thread-local variable in a **static** build and an exported accessor in a
**shared** one. Getting it backwards is silent: the wrapper would get its own thread-local that the
engine never writes, and every `EG()`/`SG()` access would read a zeroed cache.

Measured on both artifacts rather than inferred:

| Engine | Exports | Define |
|---|---|---|
| `libphp.a`, `php8embed.lib` (static) | variable `_tsrm_ls_cache` | `ZEND_ENABLE_STATIC_TSRMLS_CACHE=1` |
| `libphp.so`, `php8ts.dll` (shared) | function `tsrm_get_ls_cache` | none |

`Linkage` is derived from the artifact, so one enum covers both platforms — a deliberate choice over
an `is_windows` check, which would have been right by accident on exactly one layout.



### Why the engine work needs a C shim

PHP reports errors with `setjmp`/`longjmp` through `zend_try`/`zend_catch`. Those macros must not
cross an ordinary Rust frame — the unwind leaves Rust's own bookkeeping inconsistent. The split is
therefore:

- **C** owns the SAPI callbacks, the request lifecycle ordering, and the `zend_try` boundary.
- **Rust** owns thread pools, queueing, deadlines, buffers, recycling and the protocol.

That split is the whole design: the C half is the only place that touches Zend's macros and globals,
and the Rust half never sees a Zend structure.

### ZTS *or* NTS, and which artifact may have which

The thread model follows the **artifact**, because it is a property of what the engine is loaded into
rather than a preference:

| Artifact | Threading | Why |
|---|---|---|
| `volucer_php` (the loadable module) | **ZTS only** | it serves several lanes at once, and a non-thread-safe engine has one executor and one set of SAPI globals. Two lanes would share them: a response that is occasionally another request's body, intermittently, under load |
| `volucer-php-host` (the isolated process) | **either** | it runs one interpreter on one thread by construction, so NTS is not merely allowed — it is the useful choice, for the reason in the next section |

Both are enforced rather than documented. `volucer-php-module/build.rs` refuses an NTS SDK, and
`volucer-php-ffi/build.rs` refuses one unless the `host` feature is on. The loader independently
refuses a module whose `vm_identity` reports `thread_safe = 0`, so a hand-built module cannot slip
past a check that only reads the manifest.

`vphp_thread_attach` is the runtime half of the same rule: on an NTS engine it returns
`VPHP_THREAD_TAKEN` for any thread that did not start the engine, because `ZEND_TLS` collapses to
plain `static` there and the shared `g_attached` flag would otherwise let a second thread attach
successfully to an engine that cannot serve it. `tests/engine.rs` asserts the refusal, and it was
verified by disabling the guard: the test then fails with exactly the message it is meant to produce.

### Why NTS is worth having at all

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

### The two deadline mechanisms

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

### Building an NTS SDK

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

## Releasing: plugin packages on GitHub Releases

A tag `v*` on this repository runs `.github/workflows/release.yml`, which builds the installable
packages and attaches them to a GitHub Release. Until the OBS `volucer-php-plugin` package has a PHP
SDK to build against (OBS build VMs have no network), this is the distribution channel.

- The tag is the Volucer release the plugin pins (`v0.10.0-rc.4`): a preflight step refuses a tag
  that is not the `volucer-module` `tag =` in `Cargo.toml`, so the two names cannot drift.
- Matrix: PHP `8.5.14` and `8.3.38`, flavours `zts` and `nts`, on `ubuntu-latest`,
  `ubuntu-24.04-arm` and `windows-2022` — 12 jobs. **macOS is a separate job per architecture**
  (`macos-latest` for `aarch64-apple-darwin`, `macos-15-intel` for `x86_64-apple-darwin`) that
  builds all four combinations in a loop, so a release has 2 macOS jobs rather than 8: the Free plan
  allows 5 concurrent macOS jobs, and 8 queued jobs used to be cancelled for lack of a runner,
  blocking the release until it was re-run. The runner label must name the architecture the build
  produces (`cargo build --lib` builds for the host; nothing passes `--target`), and the names are
  not symmetric: `macos-latest`/`macos-26` are arm64, `macos-15-intel`/`macos-26-intel` are Intel.
  - On Linux and macOS the SDK is built from source in the job (`scripts/build-php-sdk.sh`);
    macOS uses Homebrew as the package provider (`/opt/homebrew` or `/usr/local`) and MacPorts
    (`/opt/local`) when that is what the host has. The macOS job builds its own PHP tree per
    combination and exports `PHP_SDK_PATH` each time, so cargo relinks the module against the new
    engine; its timeout is 180 minutes because each Intel package takes 18–28 minutes.
  - On Windows both zips are downloaded by `scripts/build-php-sdk.ps1`, which knows the toolset
    tag each branch is published under: `vs17` for 8.5, `vs16` for 8.3.
- Each package is a directory `php-<version>-<flavour>/` assembled by `examples/package`:
  `plugin.toml`, `volucer_php.so`/`.dll`/`.dylib`, the engine beside it (`libphp.so`, `libphp.dylib`
  or `php8ts.dll`/`php8.dll`), `opcache.so`/`php_opcache.dll` for the PHP versions that build
  OPcache as a shared extension (8.3 and 8.4 — 8.5 has it builtin and ships nothing), and for `nts`
  the `volucer-php-host` executable, with `SUMS` over all of it. Archives are named
  `volucer-php-<php>-<flavour>-<target>.tar.gz` (Linux and macOS) or `.zip` (Windows), with a
  `.sha256` beside each.
- The release is created as a draft, then a `verify` job downloads the published assets, checks the
  checksums, unpacks every archive into its own directory, runs
  `volucer-plugin install verify` on each package, and checks the manifest fields and the NTS host's
  `$ORIGIN` runpath (running the x86_64 host from the package with no `LD_LIBRARY_PATH`). Only then
  does `publish` flip the draft to a release. A suffix (`-rc.3`) marks it a pre-release.
- `volucer-plugin install install <package-dir> /opt/volucer/plugins` is the operator step; the
  installed directory is named from the manifest's `runtime` (`php-8.5.14`).

Two Windows details the job has to get right, both measured:

- **The engine directory must be on `PATH`.** The host links `php8ts.dll` as a shared object, and
  Windows resolves a DLL's dependencies against the process search order;
  `LOAD_WITH_ALTERED_SEARCH_PATH` adds only the *module's* directory. Without it every load fails
  with a bare `LoadLibraryExW failed` that names no missing file.
- **`direct_load` must report `linked=1`.** The suites skip on a stub module and
  `VOLUCER_REQUIRE_PHP` catches that, but asserting the loaded engine's identity is what makes "the
  build was linked" a checked fact rather than an assumption.

Two limits are worth stating rather than discovering:

- **Two PHP versions, not every version.** The release carries `8.5.14` and `8.3.38`. A newer patch of
  a branch is a matrix edit; a new branch needs a pin in `scripts/build-php-sdk.ps1` (which maps
  version to the windows.php.net toolset tag) and is otherwise the same.
- **CI runs Linux and Windows; macOS is built by the release workflow but has no engine CI job.**
  The `php-engine` suites still run only on Linux and Windows, because the only Mac available is a
  developer machine rather than a runner. It is no longer untested, though: the engine is built,
  linked and serving requests on macOS 12.7.6 (Intel), and doing so found three defects that a
  Linux-only suite could not have. See [experiments/macos/MACOS.md](experiments/macos/MACOS.md) and
  the "macOS" section below. The ordinary `CI` job still tests the crate there with no engine linked.

### PHP 8.3 and 8.4: three differences that bite

Adding 8.3 to the matrix exposed three places where PHP's older branches differ, and each is a
silent failure rather than an error:

- **OPcache is a shared extension, and only OPcache's allowlist can start it.** `ext/opcache/config.m4`
  sets `ext_shared=yes` unconditionally on 8.3 and 8.4, so an embed engine built with
  `--enable-opcache` contains no accelerator at all; and `accel_find_sapi()`
  (`ext/opcache/ZendAccelerator.c`) compares `sapi_module.name` with `strcmp` against a fixed list
  (`apache`, `fastcgi`, `cli-server`, `cgi-fcgi`, `fpm-fcgi`, `apache2handler`, `litespeed`, `uwsgi`,
  `fuzzer`, `frankenphp`, `ngx-php`, plus `cli`/`phpdbg` with `opcache.enable_cli=1`). A name outside
  it leaves OPcache loaded but never started — `opcache_get_status()` false and every script
  recompiled per request, with a startup warning as the only clue. PHP 8.5 dropped the allowlist and
  makes OPcache builtin. So: the shim's SAPI is named **`fastcgi`** (its pretty name stays "Volucer
  PHP Runtime"), and for PHP < 8.5 the shim adds a `zend_extension=<absolute path>` line to the ini it
  composes — the path found through `dladdr` on `php_module_startup` (the engine's own directory, so
  the packaged layout and the build tree both resolve), or the SDK's `lib/` as a build-time fallback
  for a statically linked engine. `build-php-sdk.sh` copies `opcache.so` beside the engine and
  `examples/package` ships it; 8.5 has no such file and the shim adds no line for it (PHP 8.5 warns
  about a `zend_extension` pointing at a builtin OPcache). `the_engine_is_a_fastcgi_sapi_with_opcache_available_without_any_host_ini`
  in `crates/volucer-php-ffi/tests/engine.rs` pins all of this.
- **`sapi_module_struct` gained `pre_request_init` in 8.5.** On 8.3 and 8.4 headers it does not exist,
  and MSVC rejects one initialiser too many with `C2078` (GCC only warns, which is why the Linux
  build never showed it). The field is `#if PHP_VERSION_ID >= 80500`.
- **Windows extensions must be linked with a toolset no newer than the core's.** `php_win32_image_compatible`
  (`win32/winutil.c`) refuses a module whose PE header says 14.44 when the core is 14.29, and PHP 8.3
  is built with `vs16` (14.29) while 8.5 is `vs17` (14.44). The test extensions in
  `volucer-php-module` choose their toolset by reading the engine DLL's linker version
  (`matching_msvc_toolset`), which needs a `VC\Tools\MSVC\14.29.*` directory on the runner — the
  hosted `windows-2022` image's `VC.Tools.142.x86.x64` component provides it. The loadable module
  itself (`volucer_php.dll`) is not subject to that check: it is loaded by Volucer with
  `LoadLibraryExW`, not by PHP's extension loader, so it does not have to share the core's toolset.

All three platforms have been run by hand against a real engine with `VOLUCER_REQUIRE_PHP=1`, so
nothing skipped. All three are **128 passed, 0 failed**, and `direct_load` passes on all three.
Compiling on one platform is not the same thing as compiling on three — the deadline code added for
macOS used `clock_gettime`, which MSVC does not have, and only building on Windows showed that.

The last macOS defect was a **restart use-after-free**: `start`, serve, `stop`, `start` again read
memory PHP's shutdown had freed. It was pre-existing — the shim from before this work reproduced it,
and so did the restart test with no deadline anywhere in it — and left alone it was a **SIGSEGV
about one run in three**, which for eight consecutive runs looked like flakiness. `MallocScribble`
made it deterministic, which is how it was finally pinned down; both `restart.rs` and
`diagnostics.rs` now set it for their child processes, so the defect can never quietly come back as
timing-dependent.

The cause was a missing `tsrm_shutdown()`. `php_module_shutdown()` ends with
`zend_ini_global_shutdown()`, which frees `registered_zend_ini_directives`; only `zend_startup()`
re-creates it, and a second `php_module_startup()` never reaches `zend_startup()` because both guard
on `module_initialized`. TSRM's thread-end handler still runs, though, so the second
`php_tsrm_startup()` reached `zend_copy_ini_directives()` and read the freed hash's element count.
`php_embed_shutdown()` ends with `tsrm_shutdown()` and drops the handler; see the "macOS" section
below and [experiments/macos/MACOS.md](experiments/macos/MACOS.md).

### macOS: the timeout defect, and how it was pinned down

Found by running the suite on a real Mac with a real engine, then reduced to a standalone reproducer
so the claim does not rest on this project's shim.

**PHP's execution timer is per-thread on Linux and process-wide on macOS, which makes a per-request
deadline impossible to express with PHP's own API.** `Zend/Zend.m4` forces the feature off outside
Linux and FreeBSD (`AS_CASE([$host_alias], [*linux*|*freebsd*],, [ZEND_MAX_EXECUTION_TIMERS=no])`), so
Darwin compiles `zend_execute_API.c`'s `setitimer(ITIMER_PROF, …)` fallback — **one timer per
process**. `php_execute_script()` arms it from the shared `max_execution_time` directive and
`php_request_shutdown()` disarms it, so another request's deadline overwrites or clears this one's.

Measured with a ~200-line reproducer against the public embed API, no shim involved
([`experiments/macos/repro-zts-timeout.c`](experiments/macos/repro-zts-timeout.c)): thread A asks for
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

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

`rust-toolchain.toml` pins the channel to the one Volucer pins, so "clean here" and "clean there"
mean the same rustfmt.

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
outside this repository, but [`experiments/benchmark/rerun.sh`](experiments/benchmark/rerun.sh) is
the run script kept here, because the three ways this sweep can silently produce zeros — no
`CLIENT_SSH`, a `bootstrap.php` that cannot find its sibling checkout, an arm that dies before its
first request — are all in it, guarded and commented.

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

## Repository boundary

| Lives here | Lives in Volucer |
|---|---|
| the PHP/Zend C shim and its Rust wrapper | the plugin manifest contract (`Manifest`, discovery, package verification) |
| the loadable `volucer_php` module and its C ABI | the module loader and the ABI header |
| the PHP engine build and SDK pinning | plugin discovery and capability negotiation |
| `volucer-php-host` | the language protocol |
| PHP conformance and benchmark suites | the `embedded_language` backend and its supervision |
| the PHP version matrix and **package assembly** | routing, TLS, static files, telemetry |

The manifest moved into Volucer in this change, for the reason `volucer-module` already lived there:
a manifest is a **promise the host enforces**, so the type that holds it belongs on the side that
refuses the mismatch. `crates/volucer-plugin` here now re-exports those types rather than defining
them, which is what keeps one definition and one owner.

## Packaging

A package is one directory per PHP version and target. `cargo run -p volucer-php-module --example
package -- <out-dir>` assembles it and writes the manifest from the build, then verifies what it
produced — a package that does not describe itself is a build failure rather than something an
operator finds later.

```text
php-8.5.13/
  plugin.toml          written by the packaging step, never hand-written
  volucer_php.so       the module: module = "volucer_php.so"
  libphp.so            the engine, BESIDE the module — see below
  ext/                 extension_dir, if the package declares one
  php.ini              optional
```

**The engine must sit beside the module, and that is not a style choice.** The module is linked with
an rpath of `$ORIGIN` (`@loader_path` on macOS), so the loader looks for the engine in the module's own
directory and nowhere else. A package that put the engine one directory down works on the machine that
built it — where the SDK also put the engine on `PATH` — and fails on every other with a message about
a missing library rather than about a broken package.

### Installing a version, atomically

A plugin root holds one directory per version, so several PHP builds can be installed side by side and
a host selects one by version:

```text
/opt/volucer/plugins/
  php-8.4.24/
  php-8.5.13/
```

```text
volucer-plugin install sums    out/php-8.5.13            # write SUMS
volucer-plugin install verify  out/php-8.5.13            # check it before shipping
volucer-plugin install install out/php-8.5.13 /opt/volucer/plugins
```

(`cargo run -p volucer-plugin --example install -- <verb> …` in a checkout.) The packaging step already
writes `SUMS`, last, so the list covers the manifest and every file it produced.

`SUMS` is `sha256`, two spaces, then the name — the format `sha256sum -c` already reads, sorted so two
releases of identical content produce identical files:

```text
7211a9f3b4b0f8c0ec575e91777125c0e5ac612ffc3dea6ca7680575bb216900  php8ts.dll
c63d4247e6e3f32097cd481956e399641d438e7ec06805bf7f3d266adf3d2667  plugin.toml
45227bd5ba5f671fe16d16972684657e5d471fe16a78a91c466d07acbc53f579  volucer_php.dll
```

The install is ordered so that no failure is visible to a host:

1. **verify the source** — a package is checked before anything is copied, because installing first and
   checking afterwards leaves a bad package where the next start finds it;
2. **refuse an occupied target** — `php-8.5.13` existing is an error, not an overwrite. Replacing a
   version is meant to be a deliberate act (remove, then install), because a silent overwrite is how
   two builds end up in one directory;
3. **copy into a sibling staging directory** on the same filesystem, so the last step is a `rename`
   rather than an interruptible recursive copy;
4. **verify the staging copy** — a short write or a full disk produces a directory that looks right and
   is not;
5. **rename** into `php-<runtime>`, where the version comes from the package's own manifest rather than
   from the caller.

Only step 5 makes the package visible, so a crash, `Ctrl-C` or full disk anywhere earlier leaves the
root exactly as it was, with no staging directory behind.

Two refusals are worth knowing because they look pedantic and are not:

- a file that is **present but not listed** in `SUMS` fails the install. `SUMS` is what the release
  vouches for, and an extra file is either a packaging mistake or something added afterwards.
- `SUMS` naming **itself** is refused. The first version of `write_sums` hashed its own previous
  output, so the second run produced a list that could never verify — and the file still looked
  plausible, which is why the test that caught it asserts on reproducibility rather than only on
  success.

**This is integrity, not authentication.** A digest proves the bytes match the archive; it does not
prove who produced the archive. Anyone who can replace the package can replace `SUMS` with it. Signing
needs a key and a trust decision that belongs to the deployment, and the installer says so rather than
implying a guarantee it does not provide.

### The isolated host: the other side of the crash-model trade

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

### `--serve`: one boot, a child per connection, over the worker protocol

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

#### What the relay hop costs, and why Volucer does not fork itself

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

The hash is hand-written ([`install.rs`](crates/volucer-plugin/src/install.rs)) rather than a `sha2`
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

### Emitting the manifest rather than writing it

Every number in it is a fact about a specific build, and each has a way of being wrong when written by
hand:

| Field | Where it comes from | What a hand-written one gets wrong |
|---|---|---|
| `runtime` | `main/php_version.h` | a package built against a different tree claims the wrong interpreter |
| `zend_module_api` | `Zend/zend_modules.h` | extensions compiled for one API load against another |
| `module` | the artifact that was built | the file name differs per platform |
| engine closure | the tree's own `deplister`, else the sibling DLLs | copying only the engine fails off the build machine |

`volucer-php-sdk`'s `Sdk::module_api` reads the header, so the packaging step cannot disagree with
the compiler that built the module.

### Verifying a package

```text
cargo run -p volucer-module --example verify-package -- /opt/volucer/plugins/php-8.5.13
```

Exit code 1 when the package is inconsistent. `volucer check` runs the same code and **fails the
check** rather than warning: every other preflight finding is a legitimate intermediate state, and a
package whose manifest disagrees with its own binary is not.

What it compares, and why each one needs the loaded module:

- the module actually opens — a module that cannot be loaded is a finding, not an absence of one [^3];
- `runtime` against what the module reports from `vm_identity`;
- `zend_module_api` against the module's own number;
- `language` against the module's own;
- the engine's presence beside the module;
- the file at `module` is a shared object rather than a text file with the right name.

[^3]: This was a real bug in the first version: a failed load returned early and reported only the
engine check, so a package whose module failed for any *other* reason came back "consistent". Caught
by verifying a package whose engine closure was incomplete.

### A Windows extension must be linked with the engine's toolset, or older

PHP reads `MajorLinkerVersion`/`MinorLinkerVersion` from a module's PE header before loading it
(`win32/winutil.c`, `php_win32_image_compatible`) and refuses one linked with a **newer** toolset than
the core, because VS 2015-2022 are forward compatible only. The PHP 8.5.13 engine records
`PHP_LINKER_MAJOR 14` / `PHP_LINKER_MINOR 44`, so an extension built with a later toolset does not load
at all:

```
Can't load module 'php_volucer_probe.dll' as it's linked with 14.52, but the core is linked with 14.44
```

This matters beyond test fixtures — it is a packaging constraint. Building extensions for this engine
on a machine whose default toolset has moved on produces artifacts the engine silently refuses, and the
message names a toolset rather than a mistake. `volucer-php-module`'s build script therefore reads the
linker version out of the engine DLL's own header and passes the newest installed MSVC at or below it
as `VCToolsVersion`, which is what `cc` honours; the fixture and any future extension build can do the
same. The engine's header stays the authority, so this follows the engine rather than a pinned image.

The ABI header (`crates/volucer-php-module/shim/volucer_php_module.h`) is the shared artifact, and it
is deliberately the *only* one: a host that includes it needs no PHP headers, no PHP libraries and no
matching compiler.

The plugin depends on published, versioned protocol crates. A plugin release pins the protocol
version it was built against and is tested against the oldest and newest Volucer it claims to
support.

**`volucer-module` resolves by tag.** It lives in the Volucer repository, because a manifest and an
ABI are promises the *host* enforces. `v0.9.0` was the first Volucer release that contained it; the
workspace manifest currently pins `v0.10.0-rc.4`, which adds the deferred request lifecycle
(`VM_CAP_DEFERRED_FINISH`) the per-request path uses, on top of the manifest `threading` field and
`probe_raw` the packaging example needs.

Two earlier arrangements are worth knowing about, because both looked correct:

- a `[patch]` over a `tag = "v0.9.0"` dependency for a tag that did not exist yet, which resolved
  only from a stale `Cargo.lock` — a fresh checkout failed with `failed to find tag v0.9.0`;
- a `path` dependency into a sibling checkout, which was honest about the situation but could never
  build in CI, where no sibling repository exists.

A tag that exists is the only spelling that is both truthful and buildable. When Volucer releases past
0.9, the pin moves with it; nothing else in this workspace depends on the crate's version.


## License

MIT — see [LICENSE](LICENSE).