# PHP SDKs and builds

This document records the SDK layouts, validation, and build/linkage decisions behind the PHP artifacts.

The PHP engine is **not** vendored here. A plugin build needs a PHP *SDK* — headers plus an embed
library — which is a different artifact from a PHP runtime.

## What the SDK must contain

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
resolve it from a plugin package — see [experiments/macos/MACOS.md](../../experiments/macos/MACOS.md).

Check any directory before building:

```sh
cargo run -p volucer-php-sdk --example inspect -- C:\php-8.5.13-zts
```

## Validated against a real Windows tree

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

## Why the SDK checks exist

Each one catches a mistake that compiles:

| Check | The mistake it catches |
|---|---|
| headers vs engine version | a devel pack from one release merged into another release's folder |
| `--disable-zts` over `php8ts.dll` | a NTS devel pack over a TS engine: TSRM symbols mismatch, or a crash on the second thread |
| an embed library must exist | a devel pack alone, which would otherwise fail as a missing archive rather than as a layout mistake |
| header version parsed, never assumed | a tree whose `include/` was not replaced when the binary was |

## Build prerequisites beyond Rust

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

## Where the SDK comes from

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

## Distributions ship NTS, and no embed library

Ubuntu's and Debian's `php8.5` and `php8.5-dev` packages are **always NTS** — `main/php_config.h`
carries `/* #undef ZTS */` — and `php8.5-dev` provides headers and `phpize` for building extension
`.so` files, not `libphp.a`. Debian does not ship a ZTS build at all, so a Linux plugin needs an SDK
tarball or a source build. `php -i | grep "PHP Extension Build"` showing `NTS` is the quickest way to
identify one.

This used to read as a dead end, and for the *module* it still is. For `volucer-php-host` it is the
opposite: the distro's NTS headers are exactly what its extensions were compiled against, and a host
process is single-threaded anyway. What is missing is only the embed library, which
`--enable-embed=shared --disable-zts` supplies.

## Building one from source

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

## Static is the right default for the FFI crate, and it was measured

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
[§ A loadable module cannot embed a static engine](loadable-module.md#a-loadable-module-cannot-embed-a-static-engine).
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

## Verified: the engine embeds and threads truly run in parallel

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

## Which linkage decides `ZEND_ENABLE_STATIC_TSRMLS_CACHE`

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
