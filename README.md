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

```
$PHP_SDK_PATH/
  include/php/            PHP headers (main/, Zend/, sapi/embed/, TSRM/ for ZTS)
  lib/
    libphp.a              Linux and macOS
    php8embed.lib         Windows (static embed)
```

A plain PHP installation is not a substitute. A stock Windows build ships `php8.dll` and can ship
`php8embed.lib` without `include/php`, which cannot be compiled against; that combination is a
*runtime*, not an SDK.

### Where the SDK comes from

The [ePHPm](https://github.com/ephpm/ephpm) project publishes exactly this artifact for the versions
this plugin targets, built with static-php-cli's `--build-embed`:

```sh
# inside a checkout of github.com/ephpm/ephpm
cargo xtask php-sdk 8.5
export PHP_SDK_PATH="$PWD/php-sdk/8.5.12-linux-x86_64-gnu"
```

The release assets are on `github.com/ephpm/php-sdk`. Check `include/php/main/php_version.h` against
the manifest's `runtime` before building: a mislabelled SDK otherwise produces a binary whose
reported version disagrees with the package it ships in.

### Build prerequisites beyond Rust

| Need | Why |
|---|---|
| `libclang` | `bindgen` generates the PHP bindings from the headers |
| C/C++ toolchain | the SAPI wrapper, and PHP's own C++ dependencies (ICU) at link time |
| NASM, on x86-64 Linux | `aws-lc-sys` assembles its crypto |
| The SDK's static dependency archives | `libssl`, `libcrypto`, `libxml2`, ICU, zlib, and the rest, in dependency order |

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
