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

## Status

This is the foundation, not a working PHP runtime yet.

| Part | State |
|---|---|
| `volucer-language-protocol` | Implemented: framing, checksum negotiation, both channel halves, streaming, telemetry, round-trip tests |
| `volucer-plugin` | Implemented: manifest, ABI negotiation, path validation, plugin discovery |
| `volucer-php-sdk` | Implemented: locates and validates a PHP embed SDK, refusing NTS-over-TS and version-mismatched pairings |
| PHP engine embedding (SAPI + bailout shim) | Not started |
| `volucer-php-host` executable | Not started |
| Volucer-side `plugin` backend | Not started; lives in the Volucer repository |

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

What a plugin package says about itself, and how Volucer finds it.
- `plugin.toml` manifest: ABI, language, exact runtime version, PHP/Zend module APIs, target triple,
  entry point, extension directory, capabilities.
- A **major** ABI mismatch is refused; a newer minor is accepted, because additions are additive.
- A PHP package must declare `php_api` and `zend_module_api`. A version string alone is not enough:
  two 8.5 builds with different module APIs cannot share extensions.
- Manifest paths must stay inside the package — a package cannot name `../host` as its executable.
- Discovery is explicit: `VOLUCER_PLUGIN_PATH` or a configured directory. There is no implicit search
  of the executable's own directory, so `plugin` versus `attach` is a configuration decision rather
  than a property of the filesystem.
- A directory that exists but has an invalid manifest is an error, not a silent skip: a plugin the
  operator believes is installed must not disappear.

## Building PHP

The PHP engine is **not** vendored here. A plugin build needs a PHP *SDK* — headers plus an embed
library — which is a different artifact from a PHP runtime.

### What the SDK must contain

The `volucer-php-sdk` crate knows three layouts and validates whichever it finds:

**`ephpm`** — the tarball from `github.com/ephpm/php-sdk`:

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

**`libclang` is not on the critical path.** Volucer's Rust side calls 57 small `ephpm_*` C functions
and exactly two PHP ones (`php_embed_init`, `php_embed_shutdown`); every Zend struct access lives in
the C wrapper. Those two signatures are written by hand, so `bindgen` — and its `libclang`
requirement — can be avoided entirely for the functions the plugin needs. That is a deliberate
simplification over copying ePHPm's binding setup, whose allowlist exists for its much larger CLI
surface.

### Where the SDK comes from

```sh
# inside a checkout of github.com/ephpm/ephpm
cargo xtask php-sdk 8.5
export PHP_SDK_PATH="$PWD/php-sdk/8.5.12-linux-x86_64-gnu"
```

The release assets are on `github.com/ephpm/php-sdk`. On Windows, download
`php-8.5.13-Win32-vs17-x64.zip` **and** `php-devel-pack-8.5.13-Win32-vs17-x64.zip` from
windows.php.net and merge them into one directory (the debug pack is optional, for symbolised
crashes). Check `include/main/php_version.h` against the manifest's `runtime` before building.

### Distributions ship NTS, and no embed library

Ubuntu's and Debian's `php8.5` and `php8.5-dev` packages are **always NTS** — `main/php_config.h`
carries `/* #undef ZTS */` — and `php8.5-dev` provides headers and `phpize` for building extension
`.so` files, not `libphp.a`. Debian does not ship a ZTS build at all, so a Linux plugin needs an SDK
tarball rather than apt packages. `php -i | grep "PHP Extension Build"` showing `NTS` is the
quickest way to identify one.


### Why the engine work needs a C shim

PHP reports errors with `setjmp`/`longjmp` through `zend_try`/`zend_catch`. Those macros must not
cross an ordinary Rust frame — the unwind leaves Rust's own bookkeeping inconsistent. The split is
therefore:

- **C** owns the SAPI callbacks, the request lifecycle ordering, and the `zend_try` boundary.
- **Rust** owns thread pools, queueing, deadlines, buffers, recycling and the protocol.

This is the structure [ePHPm's `ephpm-php` crate](https://github.com/ephpm/ephpm/tree/main/crates/ephpm-php)
uses, and it is the one this plugin should follow. ePHPm is a reference, not a dependency: its KV,
database, WebSocket and middleware subsystems are unrelated to what Volucer needs.

### ZTS, not NTS

The engine must be built with `--enable-zts` so each execution thread gets its own TSRM context. A
non-thread-safe build compiles but serialises every request through one interpreter. The SDK above is
ZTS; a hand-built engine must be too.

## Testing without a PHP SDK

Nothing here requires PHP to build or test. The protocol and manifest crates are plain Rust, and the
round-trip suite drives both channel halves against each other over a socket pair. A PHP-linked build
should be an opt-in gate — the same discipline Volucer uses with `VOLUCER_E2E=1`, so "48 passed"
cannot quietly mean "48 skipped":

```sh
cargo test --workspace              # always runs; no PHP needed
VOLUCER_PHP_E2E=1 cargo test -p volucer-php-host   # once the host exists
```

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

`rust-toolchain.toml` pins the channel to the one Volucer pins, so "clean here" and "clean there"
mean the same rustfmt.

## Repository boundary

| Lives here | Lives in Volucer |
|---|---|
| the PHP/Zend C wrapper | the plugin manifest contract |
| the PHP engine build and SDK pinning | the language protocol |
| `volucer-php-host` | plugin discovery and capability negotiation |
| PHP conformance and benchmark suites | the `plugin` backend and its supervision |
| the PHP version matrix and packaging | routing, TLS, static files, telemetry |

The plugin depends on published, versioned protocol crates. A plugin release pins the protocol
version it was built against and is tested against the oldest and newest Volucer it claims to
support.

## License

MIT — see [LICENSE](LICENSE).
