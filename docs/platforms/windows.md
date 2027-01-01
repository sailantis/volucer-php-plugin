# Windows notes

This record covers PHP-version and toolchain differences that affect Windows builds and packages.

## PHP 8.3 and 8.4: three differences that bite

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
below and [experiments/macos/MACOS.md](../../experiments/macos/MACOS.md).

## A Windows extension must be linked with the engine's toolset, or older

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
workspace manifest currently pins `v0.11.0-rc.1`, which adds the streamed request/response ABI and
structured WebSocket events the module advertises, on top of the deferred request lifecycle
(`VM_CAP_DEFERRED_FINISH`) the per-request path uses, the manifest `threading` field and
`probe_raw` the packaging example needs.

Two earlier arrangements are worth knowing about, because both looked correct:

- a `[patch]` over a `tag = "v0.9.0"` dependency for a tag that did not exist yet, which resolved
  only from a stale `Cargo.lock` — a fresh checkout failed with `failed to find tag v0.9.0`;
- a `path` dependency into a sibling checkout, which was honest about the situation but could never
  build in CI, where no sibling repository exists.

A tag that exists is the only spelling that is both truthful and buildable. When Volucer releases past
0.9, the pin moves with it; nothing else in this workspace depends on the crate's version.
